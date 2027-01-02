use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use anyhow::Context as _;
use anyhow::Error;
use anyhow::Result;

use hyper::body::Incoming;
use hyper_util::rt::TokioExecutor;
use hyper_util::rt::TokioTimer;
use hyper_util::server::conn::auto;
use itertools::Itertools;
use rustls_pki_types::pem::PemObject as _;
use rustls_pki_types::CertificateDer;
use rustls_pki_types::PrivateKeyDer;
use serde::Deserialize;
use serde::Serialize;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::TlsAcceptor;
use tower_service::Service;
use tracing::info;
use tracing::warn;

use crate::auth::load_or_generate_token;
use crate::auth::with_auth;
use crate::auth::AuthError;
use crate::connection::serve_connection;
use crate::connection::ConnectionTimeouts;
use crate::git_backend::git_index_route;
use crate::git_backend::GitBackend;
use crate::git_backend::GitBackendLimits;
use crate::index::Index;
use crate::ip_limit::IpLimiter;
use crate::pack::UnpackOptions;
use crate::pack_upload::remove_stale_uploads;
use crate::public_url::PublicUrl;
use crate::publish::crate_file_name;
use crate::publish::crate_path;
use crate::publish::is_valid_crate_name;
use crate::publish::is_valid_crate_version;
use crate::publish::migrate_legacy_paths;
use crate::publish::publish_crate;
use crate::publish::Busy;
use crate::publish::PublishQueue;
use crate::publish_body::BodyLimiter;
use crate::publish_body::BodyTimeout;
use crate::search::search_route;
use crate::serve_frontend;
use crate::serve_frontend::UploadTooLarge;
use crate::sparse_index::sparse_index;
use crate::yank::set_yanked;
use crate::yank::NotFound;
use warp::http::header::RETRY_AFTER;
use warp::http::HeaderValue;
use warp::http::Request;
use warp::http::StatusCode;
use warp::http::Uri;
use warp::reject::Reject;
use warp::Rejection;
use warp::{reply, Filter, Reply};

#[derive(Debug)]
pub(crate) struct ServerError(pub(crate) anyhow::Error);

impl Reject for ServerError {}

/// A single error that the registry returns.
#[derive(Debug, Default, Deserialize, Serialize)]
struct RegistryError {
    detail: String,
}

/// A list of errors that the registry returns in its response.
#[derive(Debug, Default, Deserialize, Serialize)]
struct RegistryErrors {
    errors: Vec<RegistryError>,
}

impl From<Error> for RegistryErrors {
    fn from(error: Error) -> Self {
        Self::from(&error)
    }
}

impl From<&Error> for RegistryErrors {
    fn from(error: &Error) -> Self {
        Self {
            errors: error
                .chain()
                .map(ToString::to_string)
                .map(|err| RegistryError { detail: err })
                .collect(),
        }
    }
}

/// The `{"ok": true}` body cargo expects from successful yank/unyank.
#[derive(Debug, Serialize)]
struct OkResponse {
    ok: bool,
}

pub enum ServerBinding {
    Addr(SocketAddr),
    Listener(TcpListener),
}

impl From<SocketAddr> for ServerBinding {
    fn from(binding_addr: SocketAddr) -> Self {
        Self::Addr(binding_addr)
    }
}

impl From<TcpListener> for ServerBinding {
    fn from(listener: TcpListener) -> Self {
        Self::Listener(listener)
    }
}

impl ServerBinding {
    #[allow(clippy::wrong_self_convention)]
    async fn to_listener(self) -> Result<TcpListener> {
        Ok(match self {
            ServerBinding::Addr(addr) => TcpListener::bind(addr).await?,
            ServerBinding::Listener(listener) => listener,
        })
    }
}

/// Convert a result back into a response.
fn response<T>(result: Result<T>) -> Result<impl warp::Reply, warp::Rejection>
where
    T: warp::Reply,
{
    match result {
        Ok(inner) => {
            info!("request status: success");
            Ok(warp::reply::with_status(
                inner.into_response(),
                StatusCode::OK,
            ))
        }
        Err(err) => Err(warp::reject::custom(ServerError(err))),
    }
    // // Registries always respond with OK and use the JSON error array to
    // // indicate problems.
    // let reply = warp::reply::with_status(response, StatusCode::OK);
    // Ok(reply)
}

/// Serve a registry at the given path on the given socket address.
///
/// `tls` is an optional `(cert_path, key_path)` PEM pair. When supplied,
/// the server terminates TLS itself and serves HTTPS; when `None` (the
/// default, unchanged behavior), it serves plain HTTP exactly as before.
/// TLS works with both a socket address and a pre-bound `TcpListener`.
/// The PEM files are loaded up front, so an unreadable or invalid
/// certificate/key is reported as an error before any connection is
/// accepted.
///
/// Serves until the process is killed; see [`serve_with_shutdown`] for a
/// variant that stops gracefully.
pub async fn serve(
    root: &Path,
    binding: impl Into<ServerBinding>,
    public_url: impl Into<PublicUrl>,
    token_file: &Path,
    tls: Option<(PathBuf, PathBuf)>,
) -> Result<()> {
    serve_with_git_limits_and_shutdown(
        root,
        binding,
        public_url,
        token_file,
        tls,
        GitBackendLimits::default(),
        std::future::pending(),
        DEFAULT_SHUTDOWN_TIMEOUT,
    )
    .await
}

/// Like [`serve`], with explicit resource limits for serving the git index
/// at `/git/index` (concurrent `git http-backend` processes, request body
/// size and per-request timeout, see #67).
pub async fn serve_with_git_limits(
    root: &Path,
    binding: impl Into<ServerBinding>,
    public_url: impl Into<PublicUrl>,
    token_file: &Path,
    tls: Option<(PathBuf, PathBuf)>,
    git_limits: GitBackendLimits,
) -> Result<()> {
    serve_with_git_limits_and_shutdown(
        root,
        binding,
        public_url,
        token_file,
        tls,
        git_limits,
        std::future::pending(),
        DEFAULT_SHUTDOWN_TIMEOUT,
    )
    .await
}

/// Default for how long [`serve_with_shutdown`] lets in-flight requests
/// finish after shutdown was requested (`serve --shutdown-timeout`).
pub const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

/// Like [`serve`], but shuts down gracefully once `shutdown` completes
/// (#69): the listening socket is closed so no new connections are
/// accepted, idle keep-alive connections are closed, and requests already
/// in flight (e.g. a publish or a `load-pack-file` upload) are allowed to
/// finish for up to `shutdown_timeout`. Returns `Ok(())` after the drain,
/// also when the timeout cut it short (remaining connections are then
/// dropped). Works the same for plain HTTP and TLS.
///
/// The `serve` CLI command passes [`shutdown_signal`] so `docker stop` /
/// Kubernetes pod termination (SIGTERM) and Ctrl-C (SIGINT) stop cleanly.
pub async fn serve_with_shutdown(
    root: &Path,
    binding: impl Into<ServerBinding>,
    public_url: impl Into<PublicUrl>,
    token_file: &Path,
    tls: Option<(PathBuf, PathBuf)>,
    shutdown: impl Future<Output = ()> + Send,
    shutdown_timeout: Duration,
) -> Result<()> {
    serve_with_git_limits_and_shutdown(
        root,
        binding,
        public_url,
        token_file,
        tls,
        GitBackendLimits::default(),
        shutdown,
        shutdown_timeout,
    )
    .await
}

/// The general form of [`serve`]: explicit git index limits (see
/// [`serve_with_git_limits`], #67) and graceful shutdown (see
/// [`serve_with_shutdown`], #69), with default connection and unpack limits (see
/// [`serve_with_limits_and_shutdown`]).
///
/// In-flight `/git/index` requests are drained like any other request: a
/// clone/fetch that is still streaming keeps its connection open and is
/// waited for, bounded by both its own git timeout and `shutdown_timeout`.
/// Work abandoned when `shutdown_timeout` elapses is dropped with the
/// runtime, which SIGKILLs the remaining `git http-backend` process groups
/// (`BackendProcess`'s `Drop`), so no git helper outlives the server.
#[allow(clippy::too_many_arguments)]
pub async fn serve_with_git_limits_and_shutdown(
    root: &Path,
    binding: impl Into<ServerBinding>,
    public_url: impl Into<PublicUrl>,
    token_file: &Path,
    tls: Option<(PathBuf, PathBuf)>,
    git_limits: GitBackendLimits,
    shutdown: impl Future<Output = ()> + Send,
    shutdown_timeout: Duration,
) -> Result<()> {
    serve_with_limits_and_shutdown(
        root,
        binding,
        public_url,
        token_file,
        tls,
        git_limits,
        ConnectionLimits::default(),
        UnpackOptions::default(),
        shutdown,
        shutdown_timeout,
    )
    .await
}

/// Limits on client connections (#79), protecting the server from idle,
/// dead or slowloris-style connections piling up until it runs out of
/// file descriptors, and other clients from one that opens too many (#124).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectionLimits {
    /// Maximum number of concurrently open client connections (plain TCP
    /// or TLS, including those still in their TLS handshake). Connections
    /// accepted beyond it are closed right away, without blocking the
    /// accept loop or shutdown (`serve --max-connections`).
    pub max_connections: usize,
    /// Maximum number of concurrently open connections from one client
    /// address (IPv6: per /64), so that a single host can't take all of
    /// `max_connections`. 0 means no such limit
    /// (`serve --max-connections-per-ip`).
    pub max_connections_per_ip: usize,
    /// How often an HTTP/2 connection's peer is sent a PING once nothing
    /// was received from it for that long.
    pub http2_keep_alive_interval: Duration,
    /// How long to wait for the PING acknowledgement before the HTTP/2
    /// connection is considered dead and closed.
    pub http2_keep_alive_timeout: Duration,
    /// How long an HTTP/2 connection may stay open without a request in
    /// progress before it is closed with GOAWAY, even if its peer answers
    /// PINGs (`serve --http2-idle-timeout`). Should be at least 30 seconds
    /// (hyper's HTTP/1 header read timeout): until a connection's first
    /// request it isn't known to be HTTP/2, so this applies to HTTP/1 too.
    pub http2_idle_timeout: Duration,
    /// Maximum number of concurrent streams (requests) per HTTP/2
    /// connection.
    pub http2_max_concurrent_streams: u32,
}

impl ConnectionLimits {
    /// Default for [`ConnectionLimits::max_connections`].
    pub const DEFAULT_MAX_CONNECTIONS: usize = 512;
    /// Default for [`ConnectionLimits::max_connections_per_ip`]: half of
    /// [`ConnectionLimits::DEFAULT_MAX_CONNECTIONS`].
    pub const DEFAULT_MAX_CONNECTIONS_PER_IP: usize = 256;
    /// Default for [`ConnectionLimits::http2_keep_alive_interval`].
    pub const DEFAULT_HTTP2_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(20);
    /// Default for [`ConnectionLimits::http2_keep_alive_timeout`].
    pub const DEFAULT_HTTP2_KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(20);
    /// Default for [`ConnectionLimits::http2_idle_timeout`].
    pub const DEFAULT_HTTP2_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
    /// Default for [`ConnectionLimits::http2_max_concurrent_streams`].
    pub const DEFAULT_HTTP2_MAX_CONCURRENT_STREAMS: u32 = 100;
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self {
            max_connections: Self::DEFAULT_MAX_CONNECTIONS,
            max_connections_per_ip: Self::DEFAULT_MAX_CONNECTIONS_PER_IP,
            http2_keep_alive_interval: Self::DEFAULT_HTTP2_KEEP_ALIVE_INTERVAL,
            http2_keep_alive_timeout: Self::DEFAULT_HTTP2_KEEP_ALIVE_TIMEOUT,
            http2_idle_timeout: Self::DEFAULT_HTTP2_IDLE_TIMEOUT,
            http2_max_concurrent_streams: Self::DEFAULT_HTTP2_MAX_CONCURRENT_STREAMS,
        }
    }
}

/// The most general form of [`serve`]: like
/// [`serve_with_git_limits_and_shutdown`], plus explicit client connection
/// limits (connection caps, HTTP/2 keep-alive, idle and stream limits, see
/// [`ConnectionLimits`], #79 and #124) and options for uploaded pack files:
/// [`UnpackOptions`], or just the limits on what they may expand to
/// ([`UnpackLimits`](crate::UnpackLimits), #82). This is what the `serve` CLI
/// command uses.
#[allow(clippy::too_many_arguments)]
pub async fn serve_with_limits_and_shutdown(
    root: &Path,
    binding: impl Into<ServerBinding>,
    public_url: impl Into<PublicUrl>,
    token_file: &Path,
    tls: Option<(PathBuf, PathBuf)>,
    git_limits: GitBackendLimits,
    connection_limits: ConnectionLimits,
    unpack_options: impl Into<UnpackOptions>,
    shutdown: impl Future<Output = ()> + Send,
    shutdown_timeout: Duration,
) -> Result<()> {
    let unpack_options = unpack_options.into();
    anyhow::ensure!(
        git_limits.max_concurrent > 0,
        "the git http-backend concurrency limit must be at least 1"
    );
    anyhow::ensure!(
        (1..=Semaphore::MAX_PERMITS).contains(&connection_limits.max_connections),
        "the connection limit must be between 1 and {}",
        Semaphore::MAX_PERMITS
    );
    anyhow::ensure!(
        !connection_limits.http2_keep_alive_interval.is_zero()
            && !connection_limits.http2_keep_alive_timeout.is_zero()
            && !connection_limits.http2_idle_timeout.is_zero(),
        "the HTTP/2 keep-alive interval and timeouts must not be zero"
    );
    anyhow::ensure!(
        connection_limits.http2_max_concurrent_streams > 0,
        "the HTTP/2 concurrent stream limit must be at least 1"
    );
    let public_url: PublicUrl = public_url.into();
    let token = Arc::new(load_or_generate_token(token_file).with_context(|| {
        format!(
            "failed to load/generate auth token from {}",
            token_file.display()
        )
    })?);

    remove_stale_uploads(root);

    let crates_folder = Arc::new(root.join("crates"));
    let index_folder = root.join("index");
    let git_index = Arc::new(
        Index::new(&index_folder, &public_url)
            .await
            .with_context(|| {
                format!(
                    "failed to create/instantiate crate index at {}",
                    index_folder.display()
                )
            })?,
    );
    // Move index/.crate files written under mixed-case names before #48
    // to the lowercase layout cargo looks up.
    migrate_legacy_paths(&git_index, &crates_folder)
        .await
        .context("failed to migrate crate paths to lowercase")?;

    // `/api/load-pack-file` merges packed crates into this index (#63).
    let frontend = serve_frontend(root, token.clone(), git_index.clone(), unpack_options);

    // `GET /me`: onboarding page with the cargo config snippet and
    // instructions for obtaining the shared token so a user can
    // `cargo login` against this registry. It stays unauthenticated (so
    // first-time setup needs no token), and for that reason it must NEVER
    // render the token itself: doing so would hand the only credential
    // guarding publish / load-pack-file to anyone who can reach the port
    // (see #41). The token is read from the token file / env var on the
    // server host instead.
    let me_url = public_url.clone();
    let me = warp::path("me")
        .and(warp::get())
        .map(move || warp::reply::html(me_page(&me_url)));

    // Serve git client requests to /git/index through `git http-backend`,
    // with a concurrency cap, body size limit and timeout (#67).
    let git_backend = Arc::new(GitBackend::new(index_folder.clone(), git_limits));
    let index = git_index_route(git_backend, remote_addr());
    // Serve the index over cargo's sparse protocol at /index/ (#55):
    // `config.json` and crate index files only (allow-listed paths, so
    // `.git/` and anything outside the index are unreachable), with
    // ETag / Last-Modified revalidation. Reads are unauthenticated, like
    // the git index.
    let sparse_index = sparse_index(index_folder.clone()).with(warp::trace::request());

    // `cargo search` (#3). Unauthenticated, like the other index reads.
    let search = search_route(index_folder.clone()).with(warp::trace::request());

    // Serve the contents of <root>/ at /crates. This allows for directly
    // downloading the .crate files, to which we redirect from the
    // download handler below.
    let crates = warp::path("crates")
        .and(
            warp::fs::dir(crates_folder.to_path_buf())
                // warp::fs::dir uses `and_then` so if file is missing it will try to find another route that match
                // until returning Method not allowed...
                // so we fix that by returning not found explicitly
                .recover(|err: Rejection| async {
                    if err.is_not_found() {
                        return Ok(reply::with_status(
                            reply::json(&RegistryError {
                                detail: "Not found".to_string(),
                            }),
                            StatusCode::NOT_FOUND,
                        ));
                    }

                    Err(err)
                }),
        )
        .with(warp::trace::request());
    let download = warp::path("api")
        .and(warp::path("v1"))
        .and(warp::path("crates"))
        .and(warp::path::param())
        .and(warp::path::param())
        .and(warp::path("download"))
        .and(
            warp::get().or(warp::head()).unify()
        )
        .and_then(move |name: String, version: String| async move {
            // Validate the name/version before using them to build any
            // file system path below. These are the same checks used on
            // the publish path (see `publish.rs` / issue #27); without
            // them, a crafted name/version (e.g. containing `../`) could
            // be used to read files outside the intended crates
            // directory via a download request.
            if !is_valid_crate_name(&name) {
                return Err(warp::reject::custom(ServerError(anyhow!(
                    "crate name '{}' is invalid: only ASCII alphanumeric characters, '-', and '_' are allowed",
                    name
                ))));
            }
            if !is_valid_crate_version(&version) {
                return Err(warp::reject::custom(ServerError(anyhow!(
                    "crate version '{}' is invalid: only ASCII alphanumeric characters, '-', '_', '.', and '+' are allowed",
                    version
                ))));
            }

            let crate_path = crate_path(&name).join(crate_file_name(&name, &version));
            let path = format!(
                "/crates/{}",
                crate_path
                    .components()
                    .map(|c| c.as_os_str().to_str().unwrap().to_string())
                    .join("/")
            );

            path.parse::<Uri>()
                .map(warp::redirect)
                .map_err(|err| warp::reject::custom(ServerError(Error::from(err))))
        })
        .with(warp::trace::request());
    // The mutating cargo Web API endpoints (publish, yank, unyank) require
    // the shared bearer token. Index fetches and crate downloads stay
    // unauthenticated to keep reads frictionless.
    //
    // Yank / unyank (issue #53) flip the `yanked` flag of a version in
    // the index and commit it, under the same lock as publishes.
    let yank_index = git_index.clone();
    let yank = warp::path("api")
        .and(warp::path("v1"))
        .and(warp::path("crates"))
        .and(warp::path::param())
        .and(warp::path::param())
        .and(warp::path("yank"))
        .and(warp::path::end())
        .and(warp::delete())
        .and(with_auth(token.clone()))
        .and_then(move |name: String, version: String| {
            let index = yank_index.clone();
            async move {
                response(
                    set_yanked(index, name, version, true)
                        .await
                        .map(|()| reply::json(&OkResponse { ok: true })),
                )
            }
        })
        .with(warp::trace::request());
    let unyank_index = git_index.clone();
    let unyank = warp::path("api")
        .and(warp::path("v1"))
        .and(warp::path("crates"))
        .and(warp::path::param())
        .and(warp::path::param())
        .and(warp::path("unyank"))
        .and(warp::path::end())
        .and(warp::put())
        .and(with_auth(token.clone()))
        .and_then(move |name: String, version: String| {
            let index = unyank_index.clone();
            async move {
                response(
                    set_yanked(index, name, version, false)
                        .await
                        .map(|()| reply::json(&OkResponse { ok: true })),
                )
            }
        })
        .with(warp::trace::request());

    let publish_bodies = Arc::new(BodyLimiter::default());
    let publish_queue = Arc::new(PublishQueue::default());
    let publish = warp::path("api")
        .and(warp::path("v1"))
        .and(warp::path("crates"))
        .and(warp::path("new"))
        .and(warp::put().or(warp::head()).unify())
        .and(warp::path::end())
        .and(with_auth(token.clone()))
        .and(warp::body::content_length_limit(20 * 1024 * 1024))
        // We cap total body size to 20 MiB to have some upper bound. At the
        // time of last check, crates.io employed a limit of 10 MiB.
        // Only a limited number of bodies is read at a time (#126), so this
        // must come after all checks that don't need the body.
        .and(warp::body::stream())
        .and_then(move |body| {
            let bodies = publish_bodies.clone();
            async move {
                bodies
                    .read(body)
                    .await
                    .map_err(|err| warp::reject::custom(ServerError(err)))
            }
        })
        .and_then(move |body| {
            let index = git_index.clone();
            let crates_folder = crates_folder.clone();
            let queue = publish_queue.clone();
            async move {
                response(
                    publish_crate(body, index, crates_folder.as_path(), &queue)
                        .await
                        .map(|()| String::new()),
                )
            }
        })
        .with(warp::trace::request());

    // For Rust installation
    let dist_dir = warp::path::path("dist").and(warp::fs::dir(root.join("dist")));
    let rustup_dir = warp::path::path("rustup").and(warp::fs::dir(root.join("rustup")));

    let routes = me
        .or(sparse_index)
        .or(frontend)
        .or(crates)
        .or(download)
        .or(search)
        .or(publish)
        .or(yank)
        .or(unyank)
        .or(dist_dir)
        .or(rustup_dir)
        .or(index)
        .recover(handle_rejection);
    let listener = binding.into().to_listener().await?;
    let tls = match tls {
        Some((cert_path, key_path)) => {
            let config = load_tls_config(&cert_path, &key_path)?;
            info!("serving with TLS on https://{}", listener.local_addr()?);
            Some(TlsAcceptor::from(config))
        }
        None => None,
    };
    run_server(
        listener,
        warp::service(routes),
        tls,
        connection_limits,
        shutdown,
        shutdown_timeout,
    )
    .await
}

/// Register handlers for SIGTERM and SIGINT (Ctrl-C on non-Unix) and
/// return a future that completes when the first of them arrives.
///
/// The handlers are installed when this function is called, not when the
/// future is first polled, so call it before starting to serve: a signal
/// that arrives during startup is then not lost (as PID 1 in a container,
/// an unhandled SIGTERM is silently ignored).
pub fn shutdown_signal() -> Result<impl Future<Output = ()> + Send + 'static> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};

        let mut terminate =
            signal(SignalKind::terminate()).context("failed to install SIGTERM handler")?;
        let mut interrupt =
            signal(SignalKind::interrupt()).context("failed to install SIGINT handler")?;
        Ok(async move {
            let name = tokio::select! {
                _ = terminate.recv() => "SIGTERM",
                _ = interrupt.recv() => "SIGINT",
            };
            info!("received {}, shutting down gracefully", name);
        })
    }
    #[cfg(not(unix))]
    {
        let ctrl_c =
            tokio::signal::windows::ctrl_c().context("failed to install Ctrl-C handler")?;
        Ok(async move {
            let mut ctrl_c = ctrl_c;
            ctrl_c.recv().await;
            info!("received Ctrl-C, shutting down gracefully");
        })
    }
}

/// How long a client may take to complete the TLS handshake before the
/// connection is dropped, so stalled handshakes don't pile up.
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a client may take to finish an HTTP/2 connection that was sent
/// a GOAWAY for being idle (or the idle timeout, if that is longer), not
/// counting time in which it is still receiving a response.
const HTTP2_MIN_CLOSE_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum size of a request's header list on HTTP/2 connections (hyper's
/// default, set explicitly so it doesn't silently change with upgrades).
const HTTP2_MAX_HEADER_LIST_SIZE: u32 = 16 * 1024;

/// Minimum time between two "connection limit reached" warnings, so a
/// flood of refused connections doesn't also flood the log.
const CONNECTION_LIMIT_WARN_INTERVAL: Duration = Duration::from_secs(10);

/// Logs refused connections: a warning at most once per
/// [`CONNECTION_LIMIT_WARN_INTERVAL`], debug messages otherwise.
#[derive(Default)]
struct RefusalLog {
    last_warning: Option<tokio::time::Instant>,
}

impl RefusalLog {
    fn refused(&mut self, limit: &str, max: usize, remote: SocketAddr) {
        let now = tokio::time::Instant::now();
        let warn_now = match self.last_warning {
            Some(last) => now.duration_since(last) >= CONNECTION_LIMIT_WARN_INTERVAL,
            None => true,
        };
        if warn_now {
            self.last_warning = Some(now);
            warn!(
                "{} of {} reached; refusing new connections (e.g. from {})",
                limit, max, remote
            );
        } else {
            tracing::debug!("{} reached; refused connection from {}", limit, remote);
        }
    }
}

/// The peer address of the connection a request arrived on.
///
/// Inserted into every request's extensions by [`run_server`]; warp's own
/// `warp::addr::remote()` is only populated by `warp::serve`, which we
/// can't use for TLS connections since warp 0.4 dropped TLS support.
#[derive(Clone, Copy, Debug)]
struct RemoteAddr(SocketAddr);

/// Filter extracting the peer address of the connection, if known.
fn remote_addr() -> impl Filter<Extract = (Option<SocketAddr>,), Error = Infallible> + Copy {
    warp::ext::optional::<RemoteAddr>().map(|addr: Option<RemoteAddr>| addr.map(|addr| addr.0))
}

/// Load a PEM certificate chain and private key (PKCS#8, PKCS#1/RSA or
/// SEC1/EC) into a rustls server config that offers HTTP/2 and HTTP/1.1
/// via ALPN.
fn load_tls_config(cert_path: &Path, key_path: &Path) -> Result<Arc<ServerConfig>> {
    let certs = CertificateDer::pem_file_iter(cert_path)
        .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
        .with_context(|| {
            format!(
                "failed to read TLS certificate(s) from {}",
                cert_path.display()
            )
        })?;
    if certs.is_empty() {
        return Err(anyhow!(
            "no PEM certificates found in {}",
            cert_path.display()
        ));
    }
    let key = PrivateKeyDer::from_pem_file(key_path)
        .with_context(|| format!("failed to read TLS private key from {}", key_path.display()))?;
    let provider = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("failed to configure TLS protocol versions")?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("invalid TLS certificate/private key pair")?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// Accept connections on `listener` until `shutdown` completes, optionally
/// terminating TLS, and serve each one (HTTP/1.1 or HTTP/2) with
/// `service`, within `limits`. On shutdown, stop accepting, then drain the
/// open connections gracefully for up to `shutdown_timeout`.
async fn run_server<S>(
    listener: TcpListener,
    service: S,
    tls: Option<TlsAcceptor>,
    limits: ConnectionLimits,
    shutdown: impl Future<Output = ()>,
    shutdown_timeout: Duration,
) -> Result<()>
where
    S: Service<Request<Incoming>, Response = warp::reply::Response, Error = Infallible>
        + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
{
    // Becomes true on shutdown. Every connection task holds a receiver until
    // its connection is closed.
    let (draining, _) = watch::channel(false);
    // One permit per open connection (#79), held by the connection's task
    // until the connection is closed.
    let connections = Arc::new(Semaphore::new(limits.max_connections));
    let connections_per_ip = IpLimiter::new(limits.max_connections_per_ip);
    let mut refusals = RefusalLog::default();
    let mut refusals_per_ip = RefusalLog::default();
    let timeouts = ConnectionTimeouts {
        http2_idle: limits.http2_idle_timeout,
        http2_close: limits.http2_idle_timeout.max(HTTP2_MIN_CLOSE_TIMEOUT),
    };
    tokio::pin!(shutdown);
    loop {
        let accepted = tokio::select! {
            // Check for shutdown first so a flood of connections can't
            // starve it.
            biased;
            () = &mut shutdown => break,
            accepted = listener.accept() => accepted,
        };
        let (stream, remote) = match accepted {
            Ok(conn) => conn,
            // A client that went away before we accepted it is not a
            // server problem; just move on to the next connection.
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                continue
            }
            Err(err) => {
                // Other accept errors (e.g. running out of file
                // descriptors) are usually transient, so back off and retry
                // (but still react to shutdown while backing off).
                tracing::error!("failed to accept connection: {}", err);
                tokio::select! {
                    biased;
                    () = &mut shutdown => break,
                    () = tokio::time::sleep(Duration::from_secs(1)) => continue,
                }
            }
        };
        // Over the cap: close the new connection right away instead of
        // waiting for a slot, so neither the accept loop nor shutdown is
        // blocked and the refused connection holds no file descriptor.
        let Some(ip_slot) = connections_per_ip.try_acquire(remote.ip()) else {
            drop(stream);
            refusals_per_ip.refused(
                "connection limit per client address",
                limits.max_connections_per_ip,
                remote,
            );
            continue;
        };
        let Ok(permit) = connections.clone().try_acquire_owned() else {
            drop(stream);
            refusals.refused("connection limit", limits.max_connections, remote);
            continue;
        };
        let service = service.clone();
        let tls = tls.clone();
        // Subscribe before spawning: the shutdown drain then also waits for
        // connections still in their TLS handshake, and a connection that
        // completes its handshake after shutdown started is closed as soon
        // as it has no request in flight.
        let shutdown = draining.subscribe();
        tokio::spawn(async move {
            let _permit = permit;
            let _ip_slot = ip_slot;
            let service = hyper::service::service_fn(move |mut request: Request<Incoming>| {
                request.extensions_mut().insert(RemoteAddr(remote));
                service.clone().call(request)
            });
            let mut builder = auto::Builder::new(TokioExecutor::new());
            // Give hyper a timer so its default HTTP/1 header read timeout
            // (30s) is actually enforced against slow clients, and against
            // ones that never send anything.
            builder.http1().timer(TokioTimer::new());
            // HTTP/2 needs a timer too, otherwise its keep-alive can't run
            // (#79): a peer that doesn't acknowledge a PING within the
            // timeout (dead, or deliberately silent) gets its connection
            // closed instead of holding it forever.
            builder
                .http2()
                .timer(TokioTimer::new())
                .keep_alive_interval(limits.http2_keep_alive_interval)
                .keep_alive_timeout(limits.http2_keep_alive_timeout)
                .max_concurrent_streams(limits.http2_max_concurrent_streams)
                .max_header_list_size(HTTP2_MAX_HEADER_LIST_SIZE);
            let result = match tls {
                Some(tls) => {
                    let stream = match timeout(TLS_HANDSHAKE_TIMEOUT, tls.accept(stream)).await {
                        Ok(Ok(stream)) => stream,
                        Ok(Err(err)) => {
                            tracing::debug!("TLS handshake with {} failed: {}", remote, err);
                            return;
                        }
                        Err(_) => {
                            tracing::debug!("TLS handshake with {} timed out", remote);
                            return;
                        }
                    };
                    serve_connection(&builder, stream, service, timeouts, shutdown).await
                }
                None => serve_connection(&builder, stream, service, timeouts, shutdown).await,
            };
            if let Err(err) = result {
                tracing::debug!("connection error with {}: {}", remote, err);
            }
        });
    }

    // Close the listening socket right away so new connections are
    // refused while we drain the existing ones.
    drop(listener);
    let deadline = tokio::time::Instant::now() + shutdown_timeout;
    info!(
        "stopped accepting connections; waiting up to {:?} for {} open connection(s) to finish",
        shutdown_timeout,
        draining.receiver_count()
    );
    draining.send_replace(true);
    let connections_done = tokio::time::timeout_at(deadline, draining.closed())
        .await
        .is_ok();
    // Publish/yank/pack-file merges finish their write + commit on
    // detached tasks that can outlive their connection (e.g. the client
    // went away); wait for those too, within the same deadline.
    let pending = crate::critical::running();
    if pending > 0 {
        info!("waiting for {} index update(s) to finish", pending);
    }
    let critical_done = crate::critical::drain(deadline).await;
    if connections_done && critical_done {
        info!("shutdown complete");
    } else {
        warn!(
            "shutdown timeout of {:?} elapsed with work still in flight; abandoning it",
            shutdown_timeout
        );
    }
    Ok(())
}

/// Render the `GET /me` HTML page: a cargo config snippet, instructions
/// for obtaining the shared token, and a mandatory security warning.
///
/// Deliberately takes no token argument: this page is served without
/// authentication, so it must not be able to leak the secret (#41).
fn me_page(public_url: &PublicUrl) -> String {
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>crates-registry &mdash; /me</title>
<style>
  body {{ font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; max-width: 760px; margin: 2rem auto; padding: 0 1rem; color: #222; }}
  h1 {{ font-size: 1.4rem; }}
  pre {{ background: #f5f5f5; border: 1px solid #ddd; border-radius: 6px; padding: 1rem; overflow-x: auto; }}
  .warning {{ background: #fff3cd; border: 1px solid #ffdf7e; border-left: 6px solid #e6a700; border-radius: 6px; padding: 1rem 1.2rem; margin: 1.5rem 0; }}
  .warning strong {{ display: block; margin-bottom: .4rem; }}
  code {{ background: #f5f5f5; padding: .15rem .35rem; border-radius: 4px; }}
  .pre-wrap {{ position: relative; }}
  .pre-wrap pre {{ margin: 0; }}
  .copy-btn {{
    position: absolute; top: .5rem; right: .5rem;
    display: inline-flex; align-items: center; justify-content: center;
    width: 2rem; height: 2rem; padding: 0;
    background: #fff; border: 1px solid #ccc; border-radius: 4px;
    cursor: pointer; color: #333;
  }}
  .copy-btn:hover {{ background: #f0f0f0; }}
  .copy-btn:focus-visible {{ outline: 2px solid #4a90d9; outline-offset: 1px; }}
  .copy-btn svg {{ width: 1rem; height: 1rem; display: block; }}
  .copy-btn .icon-check {{ display: none; color: #1a7f37; }}
  .copy-btn.copied .icon-copy {{ display: none; }}
  .copy-btn.copied .icon-check {{ display: block; }}
  .copy-btn .copied-label {{
    position: absolute; top: 50%; right: calc(100% + .4rem); transform: translateY(-50%);
    background: #1a7f37; color: #fff; font-size: .7rem; font-weight: 600;
    padding: .2rem .5rem; border-radius: 4px; white-space: nowrap;
    opacity: 0; pointer-events: none; transition: opacity .15s ease-in-out;
  }}
  .copy-btn.copied .copied-label {{ opacity: 1; }}
</style>
</head>
<body>
<h1>crates-registry authentication</h1>

<div class="warning">
<strong>&#9888;&#65039; Security Notice</strong>
This registry uses a single shared token for authentication &mdash; it is <strong>not</strong> a secure,
production-grade auth system (no per-user accounts, no revocation, no rate limiting, no TLS enforcement
by itself). Anyone who obtains the token can publish crates to this registry.
<br><br>
We strongly recommend running this server only behind a VPN or other network-level access control,
and never exposing it directly to the public internet. Treat the token as equivalent to SSH access
to this registry &mdash; protect it accordingly.
</div>

<h2>Getting the token</h2>
<p>For security, this page does <strong>not</strong> display the token. Ask the registry
administrator for it. Administrators can read it on the server host from:</p>
<ul>
<li>the token file &mdash; <code>&lt;root_registry&gt;/token.txt</code> by default, or the path passed
to <code>serve --token-file</code>; or</li>
<li>the <code>REGISTRY_TOKEN</code> environment variable, if the server was started with it set
to a non-empty value (it then overrides the token file, which is left untouched).</li>
</ul>
<p>When logging in, use the value <code>Bearer &lt;token&gt;</code> (the word <code>Bearer</code>,
a space, then the token), since Cargo sends the stored value verbatim as the
<code>Authorization</code> header.</p>

<h2>Cargo configuration</h2>
<p>First, register this registry's index with Cargo (there's no <code>cargo</code> command for
this step, so add it by hand to <code>~/.cargo/config.toml</code>). The sparse protocol below
only fetches the index files of the crates you actually use:</p>
<div class="pre-wrap">
<pre># ~/.cargo/config.toml
[registries.crates-registry]
index = "sparse+{url}/index/"</pre>
<button class="copy-btn" onclick="copyToClipboard(this)" aria-label="Copy to clipboard">
  <svg class="icon-copy" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="9" y="9" width="12" height="12" rx="2"></rect><rect x="3" y="3" width="12" height="12" rx="2"></rect></svg>
  <svg class="icon-check" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polyline points="4 12 9 18 20 6"></polyline></svg>
  <span class="copied-label" aria-hidden="true">Copied!</span>
</button>
</div>

<p>Alternatively, use the git protocol (clones the whole index; needed for Cargo older than 1.68):</p>
<div class="pre-wrap">
<pre># ~/.cargo/config.toml
[registries.crates-registry]
index = "{url}/git/index"</pre>
<button class="copy-btn" onclick="copyToClipboard(this)" aria-label="Copy to clipboard">
  <svg class="icon-copy" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="9" y="9" width="12" height="12" rx="2"></rect><rect x="3" y="3" width="12" height="12" rx="2"></rect></svg>
  <svg class="icon-check" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polyline points="4 12 9 18 20 6"></polyline></svg>
  <span class="copied-label" aria-hidden="true">Copied!</span>
</button>
</div>

<p>Then store the token by running:</p>
<div class="pre-wrap">
<pre>cargo login --registry crates-registry</pre>
<button class="copy-btn" onclick="copyToClipboard(this)" aria-label="Copy to clipboard">
  <svg class="icon-copy" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="9" y="9" width="12" height="12" rx="2"></rect><rect x="3" y="3" width="12" height="12" rx="2"></rect></svg>
  <svg class="icon-check" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polyline points="4 12 9 18 20 6"></polyline></svg>
  <span class="copied-label" aria-hidden="true">Copied!</span>
</button>
</div>
<p>and pasting <code>Bearer &lt;token&gt;</code> when prompted. This lets Cargo write
<code>~/.cargo/credentials.toml</code> itself with the correct permissions, instead of you
hand-editing that file.</p>

<p>Then publish with:</p>
<div class="pre-wrap">
<pre>cargo publish --registry crates-registry</pre>
<button class="copy-btn" onclick="copyToClipboard(this)" aria-label="Copy to clipboard">
  <svg class="icon-copy" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="9" y="9" width="12" height="12" rx="2"></rect><rect x="3" y="3" width="12" height="12" rx="2"></rect></svg>
  <svg class="icon-check" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polyline points="4 12 9 18 20 6"></polyline></svg>
  <span class="copied-label" aria-hidden="true">Copied!</span>
</button>
</div>

<script>
function copyToClipboard(button) {{
  var wrap = button.closest('.pre-wrap');
  var pre = wrap ? wrap.querySelector('pre') : button.previousElementSibling;
  var text = pre.textContent;
  navigator.clipboard.writeText(text).then(function () {{
    button.classList.add('copied');
    button.setAttribute('aria-label', 'Copied to clipboard');
    clearTimeout(button._copyResetTimer);
    button._copyResetTimer = setTimeout(function () {{
      button.classList.remove('copied');
      button.setAttribute('aria-label', 'Copy to clipboard');
    }}, 1500);
  }});
}}
</script>
</body>
</html>
"#,
        url = public_url,
    )
}

/// Convert an unhandled rejection into the cargo-expected JSON error body
/// `{"errors":[{"detail":"..."}]}`, instead of warp's default bare-status
/// response (which previously surfaced as a generic, bodyless 500 for
/// both auth failures and ordinary bad-input validation errors).
async fn handle_rejection(err: Rejection) -> Result<impl Reply, Infallible> {
    let (status, errors) = if let Some(AuthError(detail)) = err.find::<AuthError>() {
        (
            StatusCode::FORBIDDEN,
            RegistryErrors {
                errors: vec![RegistryError {
                    detail: detail.clone(),
                }],
            },
        )
    } else if let Some(ServerError(error)) = err
        .find::<ServerError>()
        .filter(|ServerError(error)| error.downcast_ref::<NotFound>().is_some())
    {
        // Unknown crate/version (e.g. yank of a version that was never
        // published).
        (StatusCode::NOT_FOUND, RegistryErrors::from(error))
    } else if let Some(ServerError(error)) = err
        .find::<ServerError>()
        .filter(|ServerError(error)| error.downcast_ref::<Busy>().is_some())
    {
        let mut resp = reply::with_status(
            reply::json(&RegistryErrors::from(error)),
            StatusCode::SERVICE_UNAVAILABLE,
        )
        .into_response();
        resp.headers_mut()
            .insert(RETRY_AFTER, HeaderValue::from(Busy::RETRY_AFTER_SECS));
        return Ok(resp);
    } else if let Some(ServerError(error)) = err
        .find::<ServerError>()
        .filter(|ServerError(error)| error.is::<BodyTimeout>())
    {
        (StatusCode::REQUEST_TIMEOUT, RegistryErrors::from(error))
    } else if let Some(ServerError(error)) = err.find::<ServerError>() {
        // Errors from `response()` callers are mostly validation/parsing
        // errors from client-supplied input, so we map them to 400 rather
        // than letting them fall through as opaque 500s with no JSON body.
        // (Server-side failures such as a failed git commit also end up
        // here for now; unknown crates/versions are 404, handled above.)
        (StatusCode::BAD_REQUEST, RegistryErrors::from(error))
    } else if err.is_not_found() {
        (
            StatusCode::NOT_FOUND,
            RegistryErrors {
                errors: vec![RegistryError {
                    detail: "Not found".to_string(),
                }],
            },
        )
    } else if err.find::<warp::reject::InvalidQuery>().is_some() {
        (
            StatusCode::BAD_REQUEST,
            RegistryErrors {
                errors: vec![RegistryError {
                    detail: "invalid query string".to_string(),
                }],
            },
        )
    } else if err.find::<warp::reject::PayloadTooLarge>().is_some()
        || err.find::<UploadTooLarge>().is_some()
    {
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            RegistryErrors {
                errors: vec![RegistryError {
                    detail: "payload too large".to_string(),
                }],
            },
        )
    } else if err.find::<warp::reject::MethodNotAllowed>().is_some() {
        (
            StatusCode::METHOD_NOT_ALLOWED,
            RegistryErrors {
                errors: vec![RegistryError {
                    detail: "method not allowed".to_string(),
                }],
            },
        )
    } else {
        tracing::error!("unhandled rejection: {:?}", err);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            RegistryErrors {
                errors: vec![RegistryError {
                    detail: "internal server error".to_string(),
                }],
            },
        )
    };

    Ok(reply::with_status(reply::json(&errors), status).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::to_string;

    /// Index updates that outlive their connection (client disconnected)
    /// are still waited for by the graceful shutdown (#69).
    #[tokio::test]
    async fn shutdown_waits_for_detached_critical_tasks() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::AsyncWriteExt as _;

        let done = Arc::new(AtomicBool::new(false));
        let started = Arc::new(tokio::sync::Notify::new());
        let route = {
            let done = done.clone();
            let started = started.clone();
            warp::any().and_then(move || {
                let done = done.clone();
                let started = started.clone();
                async move {
                    crate::critical::spawn(async move {
                        started.notify_one();
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        done.store(true, Ordering::SeqCst);
                    })
                    .await
                    .unwrap();
                    Ok::<_, Rejection>("ok")
                }
            })
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(run_server(
            listener,
            warp::service(route),
            None,
            ConnectionLimits::default(),
            async {
                let _ = rx.await;
            },
            Duration::from_secs(10),
        ));

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        started.notified().await;
        // The client goes away mid-request; the handler future is dropped
        // but the detached task keeps running.
        drop(client);
        tokio::time::sleep(Duration::from_millis(50)).await;
        tx.send(()).unwrap();
        server.await.unwrap().unwrap();
        assert!(
            done.load(Ordering::SeqCst),
            "server returned before the detached index update finished"
        );
    }

    #[test]
    fn registry_error_encoding() {
        let expected = r#"{"errors":[{"detail":"error message text"}]}"#;
        let errors = RegistryErrors {
            errors: vec![RegistryError {
                detail: "error message text".to_string(),
            }],
        };

        assert_eq!(to_string(&errors).unwrap(), expected);
    }

    #[test]
    fn me_page_uses_public_url() {
        let url: PublicUrl = "https://crates.example.org".parse().unwrap();
        let page = me_page(&url);
        assert!(page.contains(r#"index = "https://crates.example.org/git/index""#));
        assert!(page.contains(r#"index = "sparse+https://crates.example.org/index/""#));
        assert!(!page.contains("http://"));
    }

    #[test]
    fn me_page_default_is_http_server_addr() {
        let addr: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let page = me_page(&PublicUrl::from(addr));
        assert!(page.contains(r#"index = "http://127.0.0.1:5000/git/index""#));
        assert!(page.contains(r#"index = "sparse+http://127.0.0.1:5000/index/""#));
    }
}
