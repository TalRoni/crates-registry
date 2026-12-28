//! Graceful shutdown of the `serve` command on SIGTERM/SIGINT (#69).
//!
//! These tests run the real `crates-registry` binary, start a slow upload,
//! signal the process mid-request and check that the request still
//! completes, that new connections are refused meanwhile, and that the
//! process exits with status 0, for plain HTTP and TLS.
//!
//! The server binds port 0, and `/proc` tells which socket it listens on
//! (#118). A port picked by the test beforehand could be taken by another
//! process, and so could the server's port once it stops listening, so the
//! tests never probe a port to find out whether the server is up or down.
#![cfg(target_os = "linux")]

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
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
    /// Inode of the socket the server listens on.
    listener_inode: u64,
    token: String,
    /// Where the server's stderr goes; shown if the test fails.
    stderr_path: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            let stderr = std::fs::read_to_string(&self.stderr_path).unwrap_or_default();
            eprintln!("server stderr:\n{stderr}");
        }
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

    /// Whether the server still has its listening socket open. Once it is
    /// closed, the kernel refuses new connections to the server.
    fn is_listening(&self) -> bool {
        socket_inodes(self.child.id())
            .expect("failed to list the server's open files")
            .contains(&self.listener_inode)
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

/// Inodes of the sockets that process `pid` has open.
fn socket_inodes(pid: u32) -> std::io::Result<Vec<u64>> {
    let fds = std::fs::read_dir(format!("/proc/{pid}/fd"))?;
    Ok(fds
        .flatten()
        .filter_map(|fd| {
            let target = std::fs::read_link(fd.path()).ok()?;
            let inode = target
                .to_str()?
                .strip_prefix("socket:[")?
                .strip_suffix(']')?;
            inode.parse().ok()
        })
        .collect())
}

/// Address and inode of the IPv4 socket that process `pid` itself listens
/// on, if any.
///
/// Right after a spawn, the child can still show the close-on-exec sockets it
/// inherited from this process, so only call this once it is known to run its
/// own code.
fn listening_socket(pid: u32) -> Option<(SocketAddr, u64)> {
    const TCP_LISTEN: &str = "0A";
    let inodes = socket_inodes(pid).ok()?;
    let table = std::fs::read_to_string(format!("/proc/{pid}/net/tcp")).ok()?;
    // Fields: sl, local_address, rem_address, st, queues, timer, retrnsmt,
    // uid, timeout, inode.
    table.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let inode = fields.get(9)?.parse().ok()?;
        if fields[3] != TCP_LISTEN || !inodes.contains(&inode) {
            return None;
        }
        // The address is the in-memory (network order) value printed as a
        // native-endian integer; the port is in plain hex.
        let (ip, port) = fields[1].split_once(':')?;
        let ip = Ipv4Addr::from(u32::from_str_radix(ip, 16).ok()?.to_ne_bytes());
        let port = u16::from_str_radix(port, 16).ok()?;
        Some((SocketAddr::from((ip, port)), inode))
    })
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

/// Start `crates-registry serve` on a free port and wait until it listens.
async fn start_server(root: &Path, tls: bool, extra_args: &[&str]) -> Server {
    // Port 0: the kernel picks a free port as part of the bind.
    let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    try_start_server(root, bind, tls, extra_args)
        .await
        .unwrap_or_else(|err| panic!("{err}"))
}

/// Start `crates-registry serve` on `bind` and wait until that very process
/// listens. If it exits first, fails with its error output.
async fn try_start_server(
    root: &Path,
    bind: SocketAddr,
    tls: bool,
    extra_args: &[&str],
) -> Result<Server, String> {
    let stderr_path = root.join("stderr.log");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_crates-registry"));
    cmd.arg("serve")
        .arg("--root-registry")
        .arg(root.join("registry"))
        .args(["-b", &bind.to_string()])
        // The tests don't use the URLs the server hands out.
        .args(["--public-url", "http://registry.invalid"])
        .args(extra_args)
        .env_remove("REGISTRY_TOKEN")
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&stderr_path).unwrap());
    if tls {
        cmd.arg("--tls-cert")
            .arg(root.join("cert.pem"))
            .arg("--tls-key")
            .arg(root.join("key.pem"));
    }
    let mut server = Server {
        child: cmd.spawn().unwrap(),
        addr: bind,
        listener_inode: 0,
        token: String::new(),
        stderr_path,
    };

    // The index (and the token file) exist before the port is bound, so
    // once the server listens it is fully up. The token file also shows that
    // the child runs the server's code, see `listening_socket`.
    let token_path = root.join("registry").join("token.txt");
    let start = Instant::now();
    loop {
        if let Some(status) = server.child.try_wait().unwrap() {
            return Err(format!(
                "server exited during startup ({status}): {}",
                std::fs::read_to_string(&server.stderr_path).unwrap()
            ));
        }
        if token_path.exists() {
            if let Some((addr, inode)) = listening_socket(server.child.id()) {
                server.addr = addr;
                server.listener_inode = inode;
                break;
            }
        }
        if start.elapsed() >= Duration::from_secs(60) {
            return Err("server did not start listening within 60s".to_string());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    server.token = std::fs::read_to_string(&token_path)
        .unwrap()
        .trim()
        .to_string();
    Ok(server)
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
    // The server stops listening once the signal has been handled...
    let start = Instant::now();
    while server.is_listening() {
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
    // The server closes the connection after the response, instead of keeping
    // it alive, so this reads to the end. A `Connection: close` header is not
    // guaranteed: the listener is closed just before the open connections are
    // told to shut down, and the response can be sent in between.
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

    let status = server.wait_exit(Duration::from_secs(10)).await;
    assert!(status.success(), "server exited with {status}");
}

/// A server that can't bind its port fails the startup, and the process that
/// has the port is neither mistaken for the server nor connected to (#118).
#[tokio::test]
async fn startup_fails_if_another_listener_has_the_port() {
    let root = tempdir().unwrap();
    let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    other.set_nonblocking(true).unwrap();

    let result = try_start_server(root.path(), other.local_addr().unwrap(), false, &[]).await;
    let err = result.err().expect("startup must fail: the port is taken");
    assert!(err.contains("server exited during startup"), "{err}");
    assert!(err.contains("Address already in use"), "{err}");
    let accepted = other.accept().map(|(_, peer)| peer);
    assert_eq!(
        accepted.unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "nothing may connect to the other listener"
    );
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
