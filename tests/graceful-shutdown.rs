//! Graceful shutdown of the `serve` command on SIGTERM/SIGINT (#69).
//!
//! These tests run the real `crates-registry` binary, start a slow upload,
//! signal the process mid-request and check that the request still
//! completes, that new connections are refused meanwhile, and that the
//! process exits with status 0, for plain HTTP and TLS.
#![cfg(unix)]

use std::net::SocketAddr;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tempfile::tempdir;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio_rustls::rustls;
use tokio_rustls::TlsConnector;

/// Kills the server if a test panics, so no process is left behind.
struct Server {
    child: Child,
    addr: SocketAddr,
    token: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    fn signal(&self, name: &str) {
        let status = Command::new("kill")
            .arg(format!("-{name}"))
            .arg(self.child.id().to_string())
            .status()
            .unwrap();
        assert!(status.success(), "kill -{name} failed");
    }

    fn is_running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    /// Wait for the process to exit, failing after `limit`.
    async fn wait_exit(&mut self, limit: Duration) -> ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(
                start.elapsed() < limit,
                "server did not exit within {limit:?} after the signal"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// A port that was free a moment ago (the server binds it right after; a
/// collision would make startup fail loudly, not pass silently).
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Write a self-signed certificate for `localhost` and its key into `dir`,
/// returning the certificate in DER form.
fn self_signed_cert(dir: &Path) -> Vec<u8> {
    let rcgen::CertifiedKey { cert, key_pair } =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    std::fs::write(dir.join("cert.pem"), cert.pem()).unwrap();
    std::fs::write(dir.join("key.pem"), key_pair.serialize_pem()).unwrap();
    cert.der().to_vec()
}

/// Start `crates-registry serve` on a free port and wait until it answers.
async fn start_server(root: &Path, tls: bool, extra_args: &[&str]) -> Server {
    let port = free_port();
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_crates-registry"));
    cmd.arg("serve")
        .arg("--root-registry")
        .arg(root.join("registry"))
        .args(["-b", &addr.to_string(), "-s", &addr.to_string()])
        .args(extra_args)
        .env_remove("REGISTRY_TOKEN")
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    if tls {
        cmd.arg("--tls-cert")
            .arg(root.join("cert.pem"))
            .arg("--tls-key")
            .arg(root.join("key.pem"));
    }
    let mut server = Server {
        child: cmd.spawn().unwrap(),
        addr,
        token: String::new(),
    };

    // The index (and the token file) exist before the port is bound, so
    // once a connection is accepted the server is fully up.
    let start = Instant::now();
    loop {
        assert!(server.is_running(), "server exited during startup");
        if TcpStream::connect(addr).await.is_ok() {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "server did not start"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    server.token = std::fs::read_to_string(root.join("registry").join("token.txt"))
        .unwrap()
        .trim()
        .to_string();
    server
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

async fn connect(addr: SocketAddr, tls: Option<&[u8]>) -> Box<dyn Stream> {
    let tcp = TcpStream::connect(addr).await.unwrap();
    match tls {
        None => Box::new(tcp),
        Some(cert_der) => {
            let mut roots = rustls::RootCertStore::empty();
            roots.add(cert_der.to_vec().into()).unwrap();
            let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
            let mut config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
            config.alpn_protocols = vec![b"http/1.1".to_vec()];
            let connector = TlsConnector::from(Arc::new(config));
            let name = rustls_pki_types::ServerName::try_from("localhost").unwrap();
            Box::new(connector.connect(name, tcp).await.unwrap())
        }
    }
}

/// Read one HTTP response head (up to and including the blank line).
async fn read_head(stream: &mut Box<dyn Stream>) -> String {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        tokio::time::timeout(Duration::from_secs(10), stream.read_exact(&mut byte))
            .await
            .expect("timed out reading a response head")
            .unwrap();
        head.push(byte[0]);
    }
    String::from_utf8(head).unwrap()
}

/// A body that `publish` reads in full and then rejects as corrupt with a
/// cargo-style JSON 400 (so seeing that response proves the handler ran
/// to completion on the full body).
fn corrupt_publish_body() -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&4u32.to_le_bytes());
    body.extend_from_slice(b"nope");
    body.extend_from_slice(&[0u8; 4096]);
    body
}

/// Start a publish whose body is only half sent, signal the server,
/// verify it keeps draining (alive, refusing new connections), send the
/// rest and check the response and the clean exit.
async fn in_flight_request_survives_signal(tls: bool, signal: &str) {
    let root = tempdir().unwrap();
    let cert = tls.then(|| self_signed_cert(root.path()));
    let mut server = start_server(root.path(), tls, &[]).await;

    let body = corrupt_publish_body();
    let (first, rest) = body.split_at(body.len() / 2);
    let mut stream = connect(server.addr, cert.as_deref()).await;
    // `Expect: 100-continue` makes the server answer `100 Continue` once
    // the publish handler starts reading the body, so we know for sure the
    // request is in flight before signalling.
    let head = format!(
        "PUT /api/v1/crates/new HTTP/1.1\r\nHost: localhost\r\n\
         Authorization: Bearer {}\r\nContent-Length: {}\r\n\
         Expect: 100-continue\r\n\r\n",
        server.token,
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let interim = read_head(&mut stream).await;
    assert!(interim.starts_with("HTTP/1.1 100"), "{interim}");
    stream.write_all(first).await.unwrap();
    stream.flush().await.unwrap();

    server.signal(signal);
    // New connections are refused once the signal has been handled...
    let start = Instant::now();
    while TcpStream::connect(server.addr).await.is_ok() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "new connections must be refused once shutdown started"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // ...while the server keeps running for the in-flight request.
    assert!(
        server.is_running(),
        "server must keep running while a request is in flight"
    );

    stream.write_all(rest).await.unwrap();
    stream.flush().await.unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut response))
        .await
        .expect("response to the in-flight request timed out")
        .ok();
    let response = String::from_utf8_lossy(&response);
    assert!(
        response.starts_with("HTTP/1.1 400"),
        "in-flight request must complete; got: {response}"
    );
    assert!(response.contains("\"errors\""), "{response}");
    // Shutting down: the server closes the connection after the response.
    assert!(
        response.to_ascii_lowercase().contains("connection: close"),
        "{response}"
    );

    let status = server.wait_exit(Duration::from_secs(10)).await;
    assert!(status.success(), "server exited with {status}");
}

#[tokio::test]
async fn sigterm_lets_in_flight_request_finish_http() {
    in_flight_request_survives_signal(false, "TERM").await;
}

#[tokio::test]
async fn sigterm_lets_in_flight_request_finish_tls() {
    in_flight_request_survives_signal(true, "TERM").await;
}

#[tokio::test]
async fn sigint_lets_in_flight_request_finish_http() {
    in_flight_request_survives_signal(false, "INT").await;
}

/// Idle keep-alive connections don't hold up shutdown, and with nothing
/// in flight the server exits promptly.
#[tokio::test]
async fn sigterm_with_idle_connections_exits_promptly() {
    let root = tempdir().unwrap();
    let mut server = start_server(root.path(), false, &[]).await;

    // An idle connection that has completed a keep-alive request...
    let mut idle = connect(server.addr, None).await;
    idle.write_all(b"GET /me HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut buf = [0u8; 12];
    idle.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"HTTP/1.1 200");
    // ...and one that never sent anything.
    let _silent = connect(server.addr, None).await;

    server.signal("TERM");
    let status = server.wait_exit(Duration::from_secs(5)).await;
    assert!(status.success(), "server exited with {status}");
}

/// A request that never finishes can't block shutdown beyond
/// `--shutdown-timeout`; the process still exits 0.
#[tokio::test]
async fn shutdown_timeout_bounds_the_drain() {
    let root = tempdir().unwrap();
    let mut server = start_server(root.path(), false, &["--shutdown-timeout", "1"]).await;

    let mut stuck = connect(server.addr, None).await;
    let head = format!(
        "PUT /api/v1/crates/new HTTP/1.1\r\nHost: localhost\r\n\
         Authorization: Bearer {}\r\nContent-Length: 1000\r\n\
         Expect: 100-continue\r\n\r\n",
        server.token
    );
    stuck.write_all(head.as_bytes()).await.unwrap();
    let interim = read_head(&mut stuck).await;
    assert!(interim.starts_with("HTTP/1.1 100"), "{interim}");
    // Part of the body, then nothing: the request never completes.
    stuck.write_all(b"partial").await.unwrap();

    let signalled = Instant::now();
    server.signal("TERM");
    let status = server.wait_exit(Duration::from_secs(10)).await;
    let elapsed = signalled.elapsed();
    assert!(status.success(), "server exited with {status}");
    assert!(
        elapsed >= Duration::from_millis(900),
        "server must wait for the in-flight request, exited after {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "--shutdown-timeout 1 must bound the drain, exited after {elapsed:?}"
    );
}

/// PIDs of live (non-zombie) processes whose environment has a
/// `GIT_PROJECT_ROOT` under `root`, i.e. `git http-backend` processes (and
/// their descendants) serving this test's registry.
fn git_backend_processes(root: &Path) -> Vec<u32> {
    let needle = format!("GIT_PROJECT_ROOT={}", root.display());
    let mut pids = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let state = std::fs::read_to_string(entry.path().join("stat")).unwrap_or_default();
        // Field 3 (after the parenthesised command) is the state; skip zombies.
        if state
            .rsplit_once(") ")
            .is_some_and(|(_, rest)| rest.starts_with('Z'))
        {
            continue;
        }
        let Ok(environ) = std::fs::read(entry.path().join("environ")) else {
            continue;
        };
        if environ
            .split(|&b| b == 0)
            .any(|var| var.starts_with(needle.as_bytes()))
        {
            pids.push(pid);
        }
    }
    pids
}

/// A `/git/index` request stalled mid-body (#67) is drained like any other
/// request, bounded by `--shutdown-timeout`, and its `git http-backend`
/// process does not outlive the server.
#[tokio::test]
async fn shutdown_kills_in_flight_git_http_backend() {
    let root = tempdir().unwrap();
    let mut server = start_server(root.path(), false, &["--shutdown-timeout", "1"]).await;

    let mut stuck = connect(server.addr, None).await;
    let head = "POST /git/index/git-upload-pack HTTP/1.1\r\nHost: localhost\r\n\
                Content-Type: application/x-git-upload-pack-request\r\n\
                Content-Length: 1000\r\n\r\n";
    stuck.write_all(head.as_bytes()).await.unwrap();
    // Part of the body, then nothing: http-backend waits for the rest.
    stuck.write_all(b"0032want ").await.unwrap();
    stuck.flush().await.unwrap();

    let start = Instant::now();
    while git_backend_processes(root.path()).is_empty() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "git http-backend was not spawned for the stalled request"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let signalled = Instant::now();
    server.signal("TERM");
    let status = server.wait_exit(Duration::from_secs(10)).await;
    let elapsed = signalled.elapsed();
    assert!(status.success(), "server exited with {status}");
    assert!(
        elapsed >= Duration::from_millis(900),
        "server must wait for the in-flight git request, exited after {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "--shutdown-timeout 1 must bound the drain, exited after {elapsed:?}"
    );

    // The process groups are SIGKILLed when the server drops the abandoned
    // requests; give the kernel a moment to deliver it.
    let start = Instant::now();
    loop {
        let left = git_backend_processes(root.path());
        if left.is_empty() {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "git http-backend processes outlived the server: {left:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(stuck);
}
