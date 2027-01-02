use std::fs::create_dir;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use anyhow::anyhow;
use anyhow::bail;
use anyhow::Context as _;
use anyhow::Result;
use reqwest::header::USER_AGENT;
use reqwest::{Method, StatusCode, Url};
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::spawn;
use tokio::task::JoinHandle;

use crates_registry::{
    load_or_generate_token, serve, serve_with_git_limits, serve_with_limits_and_shutdown, unpack,
    ConnectionLimits, GitBackendLimits, PublicUrl, UnpackLimits, UnpackOptions,
};

const REGISTRY: &str = "e2e-test-registry";

/// A locator for a registry.
enum Locator {
    /// A path on the file system to the root of the registry.
    Path(PathBuf),
    /// A socket address for HTTP based access of the registry.
    Socket(SocketAddr),
    /// A socket address for access via the sparse index protocol.
    Sparse(SocketAddr),
}

async fn get_listener_in_available_port() -> TcpListener {
    for port in 5000..6000 {
        match TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => return listener,
            Err(_) => continue,
        }
    }
    panic!("No port available");
}

async fn send_download_request(
    addr: SocketAddr,
    method: Method,
    pkg_name: &str,
    ver: &str,
) -> StatusCode {
    let client = reqwest::Client::new();

    let base_url = format!("http://{}/api/v1/crates", addr);

    client
        .request(
            method,
            format!("{}/{}/{}/download", base_url, pkg_name, ver),
        )
        .header(USER_AGENT, "cargo-upload")
        .send()
        .await
        .expect("Failed to send request")
        .status()
}

/// Append data to a file.
fn append<B>(file: &Path, data: B) -> Result<()>
where
    B: AsRef<[u8]>,
{
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
        .context("failed to open file for writing")?;

    file.write(data.as_ref()).context("failed to append data")?;
    Ok(())
}

/// Set up the cargo home directory to use.
fn setup_cargo_home(root: &Path, registry_locator: Locator, token: &str) -> Result<PathBuf> {
    let home = root.join(".cargo");
    create_dir(&home).context("failed to create cargo home directory")?;
    let config = home.join("config.toml");
    let data = match registry_locator {
        Locator::Path(path) => {
            format!(
                r#"
[registries.{registry}]
index = "{path}"
token = "Bearer {token}"
"#,
                registry = REGISTRY,
                path =
                    Url::from_file_path(path).map_err(|_| anyhow!("Can't convert path to url"))?,
                token = token,
            )
        }
        Locator::Socket(addr) => {
            format!(
                r#"
[registries.{registry}]
index = "http://{addr}/git/index"
token = "Bearer {token}"
"#,
                registry = REGISTRY,
                addr = addr,
                token = token,
            )
        }
        Locator::Sparse(addr) => {
            format!(
                r#"
[registries.{registry}]
index = "sparse+http://{addr}/index/"
token = "Bearer {token}"
"#,
                registry = REGISTRY,
                addr = addr,
                token = token,
            )
        }
    };

    append(&config, data)?;
    Ok(home)
}

/// Run a cargo command.
async fn cargo<'s, I>(home: &Path, args: I) -> Result<()>
where
    I: IntoIterator<Item = &'s str>,
{
    let mut command = Command::new("cargo");
    command.env("CARGO_HOME", home).args(args);

    let handle = tokio::task::spawn_blocking(move || {
        let status = command.status().context("failed to execute cargo")?;
        if !status.success() {
            bail!("cargo failed execution")
        }
        Ok(())
    });
    handle.await.unwrap()
}

/// Run 'cargo init' with the provided arguments and some sensible
/// default ones.
async fn cargo_init<'s, I>(home: &Path, args: I) -> Result<()>
where
    I: IntoIterator<Item = &'s str>,
{
    let args = vec!["init", "--vcs", "none", "--registry", REGISTRY]
        .into_iter()
        .chain(args);

    cargo(home, args).await
}

/// Run 'cargo publish' with the provided arguments and some sensible
/// default ones.
async fn cargo_publish<'s, I>(home: &Path, args: I) -> Result<()>
where
    I: IntoIterator<Item = &'s str>,
{
    let args = vec![
        "publish",
        "--locked",
        "--no-verify",
        "--allow-dirty",
        "--registry",
        REGISTRY,
    ]
    .into_iter()
    .chain(args);

    cargo(home, args).await
}

/// Serve our registry.
///
/// Returns the registry's temp-dir guard (must be kept alive by the
/// caller for the duration of the test — dropping it deletes the
/// directory on disk, which previously happened immediately on return
/// here since the `TempDir` wasn't threaded through, silently causing
/// the server to recreate an empty root/token file out from under the
/// already-configured cargo client).
async fn serve_registry() -> (JoinHandle<()>, tempfile::TempDir, SocketAddr, String) {
    let root = tempdir().unwrap();
    let path = root.path();
    let listener = get_listener_in_available_port().await;
    let addr = listener.local_addr().unwrap();
    let token_file = path.join("token.txt");
    let token = load_or_generate_token(&token_file).unwrap();

    let server = move || {
        let path = path.to_owned();
        let addr = addr;
        let token_file = token_file.clone();
        async move {
            serve(&path, listener, addr, &token_file, None)
                .await
                .unwrap()
        }
    };
    let handle = spawn(server());

    (handle, root, addr, token)
}

/// Check that we can publish a crate.
#[tokio::test]
async fn publish() {
    let (_handle, _reg_root, addr, token) = serve_registry().await;

    let src_root = tempdir().unwrap();
    let src_root = src_root.path();
    let home = setup_cargo_home(src_root, Locator::Socket(addr), &token).unwrap();

    let my_lib = src_root.join("my-lib");
    cargo_init(&home, ["--lib", my_lib.to_str().unwrap()])
        .await
        .unwrap();

    cargo_publish(
        &home,
        [
            "--manifest-path",
            my_lib.join("Cargo.toml").to_str().unwrap(),
        ],
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn publish_without_token_is_forbidden() {
    let (_handle, _reg_root, addr, _token) = serve_registry().await;

    let src_root = tempdir().unwrap();
    let src_root = src_root.path();
    // Use an obviously wrong token so the server rejects the publish.
    let home = setup_cargo_home(src_root, Locator::Socket(addr), "not-the-real-token").unwrap();

    let my_lib = src_root.join("my-lib");
    cargo_init(&home, ["--lib", my_lib.to_str().unwrap()])
        .await
        .unwrap();

    let result = cargo_publish(
        &home,
        [
            "--manifest-path",
            my_lib.join("Cargo.toml").to_str().unwrap(),
        ],
    )
    .await;

    assert!(result.is_err(), "publish with an invalid token should fail");
}

#[tokio::test]
async fn publish_and_consume_download_endpoint() {
    let (_handle, _reg_root, addr, token) = serve_registry().await;

    let src_root = tempdir().unwrap();
    let src_root = src_root.path();
    let home = setup_cargo_home(src_root, Locator::Socket(addr), &token).unwrap();

    let my_lib = src_root.join("my-lib");
    cargo_init(&home, ["--lib", my_lib.to_str().unwrap()])
        .await
        .unwrap();

    cargo_publish(
        &home,
        [
            "--manifest-path",
            my_lib.join("Cargo.toml").to_str().unwrap(),
        ],
    )
    .await
    .unwrap();

    // "/crates/my/-l/my-lib-0.1.0.crate"
    let existing_crate_and_version_status =
        send_download_request(addr, Method::GET, "my-lib", "0.1.0").await;
    assert_eq!(existing_crate_and_version_status, 200);

    let existing_crate_and_version_status =
        send_download_request(addr, Method::HEAD, "my-lib", "0.1.0").await;
    assert_eq!(existing_crate_and_version_status, 200);

    let existing_crate_and_missing_version_status =
        send_download_request(addr, Method::GET, "my-lib", "99.99.99").await;
    assert_eq!(existing_crate_and_missing_version_status, 404);

    let existing_crate_and_missing_version_status =
        send_download_request(addr, Method::HEAD, "my-lib", "99.99.99").await;
    assert_eq!(existing_crate_and_missing_version_status, 404);

    let missing_crate_and_status = send_download_request(
        addr,
        Method::GET,
        "ba93ba78-f47a-4a37-b25b-1c713e5d11f8",
        "99.99.99",
    )
    .await;
    assert_eq!(missing_crate_and_status, 404);

    let missing_crate_and_status = send_download_request(
        addr,
        Method::HEAD,
        "ba93ba78-f47a-4a37-b25b-1c713e5d11f8",
        "99.99.99",
    )
    .await;
    assert_eq!(missing_crate_and_status, 404);
}

/// A crafted name or version containing a path traversal sequence must
/// be rejected with 400, not used to build a file system path (see
/// issue #27: the write-side/publish traversal was fixed first, this
/// covers the matching read-side/download traversal).
#[tokio::test]
async fn download_rejects_path_traversal() {
    let (_handle, _reg_root, addr, _token) = serve_registry().await;

    let traversal_name_status =
        send_download_request(addr, Method::GET, "..%2f..%2f..%2fetc%2fpasswd", "1.0.0").await;
    assert_eq!(traversal_name_status, 400);

    let traversal_version_status =
        send_download_request(addr, Method::GET, "my-lib", "..%2f..%2f..%2fetc%2fpasswd").await;
    assert_eq!(traversal_version_status, 400);

    let invalid_charset_status =
        send_download_request(addr, Method::GET, "my-lib", "1.0.0%5Cevil").await;
    assert_eq!(invalid_charset_status, 400);
}

async fn test_publish_and_consume(registry_locator: Locator, token: &str) {
    let src_root = tempdir().unwrap();
    let src_root = src_root.path();
    let home = setup_cargo_home(src_root, registry_locator, token).unwrap();

    // Create a library crate, my-lib, and have it export a function, foo.
    let my_lib = src_root.join("my-lib");
    cargo_init(&home, ["--lib", my_lib.to_str().unwrap()])
        .await
        .unwrap();
    let data = "pub fn foo() {}\n";
    append(&my_lib.join("src").join("lib.rs"), data).unwrap();

    cargo_publish(
        &home,
        [
            "--manifest-path",
            my_lib.join("Cargo.toml").to_str().unwrap(),
        ],
    )
    .await
    .unwrap();

    // Create a binary create, my-bin, and make it consume my-lib::foo.
    let my_bin = src_root.join("my-bin");
    let cargo_toml = my_bin.join("Cargo.toml");
    cargo_init(&home, ["--bin", my_bin.to_str().unwrap()])
        .await
        .unwrap();
    let data = format!(r#"my-lib = {{version = "*", registry = "{}"}}"#, REGISTRY);
    append(&cargo_toml, data).unwrap();

    let data = "#[allow(unused_imports)] use my_lib::foo;\n";
    append(&my_bin.join("src").join("main.rs"), data).unwrap();

    // Now check the program. If we were unable to pull my-lib from the
    // registry we'd get an error here.
    cargo(
        &home,
        ["check", "--manifest-path", cargo_toml.to_str().unwrap()],
    )
    .await
    .unwrap();
}

/// Check that we can consume a published crate over HTTP.
#[tokio::test]
async fn get_http() {
    let (_handle, _root, addr, token) = serve_registry().await;
    test_publish_and_consume(Locator::Socket(addr), &token).await
}

/// A crate with uppercase letters in its name must be resolvable by
/// cargo, which looks up index files by the lowercased name (#48).
#[tokio::test]
async fn mixed_case_crate_can_be_published_and_consumed() {
    let (_handle, reg_root, addr, token) = serve_registry().await;

    let src_root = tempdir().unwrap();
    let src_root = src_root.path();
    let home = setup_cargo_home(src_root, Locator::Socket(addr), &token).unwrap();

    let my_lib = src_root.join("MyLib");
    cargo_init(
        &home,
        ["--lib", "--name", "MyLib", my_lib.to_str().unwrap()],
    )
    .await
    .unwrap();
    append(&my_lib.join("src").join("lib.rs"), "pub fn foo() {}\n").unwrap();
    cargo_publish(
        &home,
        [
            "--manifest-path",
            my_lib.join("Cargo.toml").to_str().unwrap(),
        ],
    )
    .await
    .unwrap();

    assert!(reg_root.path().join("index/my/li/mylib").is_file());
    assert!(reg_root
        .path()
        .join("crates/my/li/mylib-0.1.0.crate")
        .is_file());
    assert_eq!(
        send_download_request(addr, Method::GET, "MyLib", "0.1.0").await,
        200
    );

    let my_bin = src_root.join("my-bin");
    let cargo_toml = my_bin.join("Cargo.toml");
    cargo_init(&home, ["--bin", my_bin.to_str().unwrap()])
        .await
        .unwrap();
    let data = format!(r#"MyLib = {{version = "*", registry = "{}"}}"#, REGISTRY);
    append(&cargo_toml, data).unwrap();
    append(
        &my_bin.join("src").join("main.rs"),
        "#[allow(unused_imports)] use MyLib::foo;\n",
    )
    .unwrap();

    cargo(
        &home,
        ["check", "--manifest-path", cargo_toml.to_str().unwrap()],
    )
    .await
    .unwrap();
}

/// Check that we can consume a published crate through the file system.
#[tokio::test]
async fn get_filesystem() {
    let (_handle, root, _, token) = serve_registry().await;
    test_publish_and_consume(Locator::Path(root.path().join("index")), &token).await
}

/// `GET /me` is intentionally unauthenticated (the server is expected to
/// run behind a VPN / network-level access control, and first-time setup
/// must not require already knowing the token), so a plain request without
/// any `Authorization` header must succeed. Because it is unauthenticated,
/// the body must NOT contain the shared token (#41) — otherwise the token
/// guarding publish / load-pack-file would be readable by anyone who can
/// reach the port. It must still carry the cargo config snippet and tell
/// the user where to obtain the token.
#[tokio::test]
async fn me_endpoint_does_not_leak_token() {
    let (_handle, _reg_root, addr, token) = serve_registry().await;

    let client = reqwest::Client::new();
    let response = client
        .get(format!("http://{}/me", addr))
        .send()
        .await
        .expect("failed to send request to /me");

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("failed to read /me body");
    assert!(
        !body.contains(&token),
        "unauthenticated /me body must not contain the shared token"
    );
    assert!(
        body.contains(&format!("index = \"http://{}/git/index\"", addr)),
        "expected /me body to contain the cargo registry config snippet"
    );
    assert!(
        body.contains("token.txt") && body.contains("REGISTRY_TOKEN"),
        "expected /me body to explain where to obtain the token"
    );
}

/// With `--public-url`, the served index' `config.json` and the `/me`
/// snippet advertise that origin instead of `http://<server-addr>` (#46).
#[tokio::test]
async fn public_url_is_advertised_in_config_and_me() {
    let root = tempdir().unwrap();
    let path = root.path().to_owned();
    let listener = get_listener_in_available_port().await;
    let addr = listener.local_addr().unwrap();
    let token_file = path.join("token.txt");
    let public_url: PublicUrl = "https://crates.example.org".parse().unwrap();

    let server_path = path.clone();
    let _handle = spawn(async move {
        serve(&server_path, listener, public_url, &token_file, None)
            .await
            .unwrap()
    });

    // `/me` answering means `serve()` has finished creating the index
    // (including `config.json`) and is accepting requests.
    let client = reqwest::Client::new();
    let body = client
        .get(format!("http://{}/me", addr))
        .send()
        .await
        .expect("failed to fetch /me")
        .text()
        .await
        .unwrap();

    let config = std::fs::read_to_string(path.join("index").join("config.json")).unwrap();
    let config: serde_json::Value = serde_json::from_str(&config).unwrap();
    assert_eq!(
        config["dl"],
        "https://crates.example.org/api/v1/crates/{crate}/{version}/download"
    );
    assert_eq!(config["api"], "https://crates.example.org");

    assert!(body.contains(r#"index = "https://crates.example.org/git/index""#));
}

/// A missing or malformed `Authorization` header must be rejected (403)
/// on every protected (auth-gated) route: `/api/v1/crates/new` and
/// `/api/load-pack-file`.
#[tokio::test]
async fn protected_routes_reject_missing_or_malformed_auth_header() {
    let (_handle, _reg_root, addr, token) = serve_registry().await;

    let client = reqwest::Client::new();
    let base = format!("http://{}", addr);

    // No Authorization header at all.
    let response = client
        .put(format!("{}/api/v1/crates/new", base))
        .body(Vec::<u8>::new())
        .send()
        .await
        .expect("failed to send request");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // Malformed header: missing the required "Bearer " scheme prefix.
    let response = client
        .put(format!("{}/api/v1/crates/new", base))
        .header("Authorization", token.clone())
        .body(Vec::<u8>::new())
        .send()
        .await
        .expect("failed to send request");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // Wrong scheme entirely.
    let response = client
        .put(format!("{}/api/v1/crates/new", base))
        .header("Authorization", "Basic dXNlcjpwYXNz")
        .body(Vec::<u8>::new())
        .send()
        .await
        .expect("failed to send request");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // Same checks against /api/load-pack-file, now that it's gated too.
    let response = client
        .put(format!("{}/api/load-pack-file", base))
        .header("Content-Type", "application/x-tar")
        .body(Vec::<u8>::new())
        .send()
        .await
        .expect("failed to send request");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let response = client
        .put(format!("{}/api/load-pack-file", base))
        .header("Content-Type", "application/x-tar")
        .header("Authorization", "Bearer not-the-real-token")
        .body(Vec::<u8>::new())
        .send()
        .await
        .expect("failed to send request");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

/// A publish whose `.crate` is not a valid crate is rejected with a
/// cargo-format 400 (issue #65), and nothing is indexed.
#[tokio::test]
async fn publish_of_corrupt_crate_is_rejected_with_400() {
    let (_handle, reg_root, addr, token) = serve_registry().await;

    let json = serde_json::json!({
        "name": "corrupt", "vers": "1.0.0", "deps": [], "features": {},
        "authors": [], "keywords": [], "categories": [], "badges": {},
    })
    .to_string();
    let data = b"definitely not a gzip'd tar";
    let mut body = Vec::new();
    body.extend_from_slice(&(json.len() as u32).to_le_bytes());
    body.extend_from_slice(json.as_bytes());
    body.extend_from_slice(&(data.len() as u32).to_le_bytes());
    body.extend_from_slice(data);

    let response = reqwest::Client::new()
        .put(format!("http://{addr}/api/v1/crates/new"))
        .header("Authorization", format!("Bearer {token}"))
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let errors: serde_json::Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
    let details = errors["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["detail"].as_str().unwrap().to_string())
        .collect::<Vec<_>>()
        .join(": ");
    assert!(details.starts_with("invalid crate file"), "{details}");
    assert!(!reg_root.path().join("index/co/rr/corrupt").exists());
    assert!(!reg_root.path().join("crates/co").exists());
}

/// Of one publish more than the server admits at a time, one is refused with
/// a cargo-format 503 and `Retry-After` (issue #120), and writes nothing.
#[tokio::test]
async fn publish_beyond_the_queue_bound_gets_503() {
    use std::os::unix::io::AsRawFd as _;

    /// `MAX_PENDING_PUBLISHES` in `src/publish.rs`.
    const ADMITTED: usize = 16;

    let (_handle, reg_root, addr, token) = serve_registry().await;
    let client = reqwest::Client::new();
    // Also waits until the server has set up (and unlocked) the index.
    client
        .get(format!("http://{addr}/index/config.json"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    // Hold the index lock, so that no admitted publish can finish.
    let lock_path = reg_root
        .path()
        .join("index/.git/crates-registry-index.lock");
    let lock = OpenOptions::new().write(true).open(lock_path).unwrap();
    // Blocks only while a child process just started by another test still
    // has the server's (closed) lock file open.
    // SAFETY: `lock` keeps the file descriptor open during the call.
    let ret = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) };
    assert_eq!(ret, 0, "{}", std::io::Error::last_os_error());

    let (tx, mut responses) = tokio::sync::mpsc::unbounded_channel();
    for i in 0..=ADMITTED {
        let name = format!("queued{i}");
        let manifest = format!("[package]\nname = \"{name}\"\nversion = \"1.0.0\"\n");
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::default(),
        ));
        let mut header = tar::Header::new_gnu();
        header.set_size(manifest.len() as u64);
        header.set_mode(0o644);
        tar.append_data(
            &mut header,
            format!("{name}-1.0.0/Cargo.toml"),
            manifest.as_bytes(),
        )
        .unwrap();
        let data = tar.into_inner().unwrap().finish().unwrap();
        let json = serde_json::json!({
            "name": name, "vers": "1.0.0", "deps": [], "features": {},
            "authors": [], "keywords": [], "categories": [], "badges": {},
        })
        .to_string();
        let mut body = Vec::new();
        body.extend_from_slice(&(json.len() as u32).to_le_bytes());
        body.extend_from_slice(json.as_bytes());
        body.extend_from_slice(&(data.len() as u32).to_le_bytes());
        body.extend_from_slice(&data);
        let request = client
            .put(format!("http://{addr}/api/v1/crates/new"))
            .header("Authorization", format!("Bearer {token}"))
            .body(body);
        let tx = tx.clone();
        spawn(async move {
            let _ = tx.send((name, request.send().await.unwrap()));
        });
    }
    drop(tx);

    let timeout = std::time::Duration::from_secs(60);
    let (refused, response) = tokio::time::timeout(timeout, responses.recv())
        .await
        .expect("no publish was refused")
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()["retry-after"], "5");
    let errors: serde_json::Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
    assert_eq!(
        errors["errors"][0]["detail"],
        "too many publishes are in progress, retry later"
    );

    drop(lock);
    let mut stored = 0;
    while let Some((name, response)) = tokio::time::timeout(timeout, responses.recv())
        .await
        .unwrap()
    {
        assert_eq!(response.status(), StatusCode::OK, "{name}");
        stored += 1;
    }
    assert_eq!(stored, ADMITTED);
    let index_dir = reg_root.path().join("index/qu/eu");
    assert!(index_dir.is_dir());
    assert!(!index_dir.join(&refused).exists());
    assert!(!reg_root
        .path()
        .join(format!("crates/qu/eu/{refused}-1.0.0.crate"))
        .exists());
}

/// Start a publish on a new connection and wait for the first response line.
/// With `Expect: 100-continue`, that is `100 Continue` as soon as the server
/// reads the body, of which nothing is sent.
async fn start_publish(
    addr: SocketAddr,
    auth: &str,
) -> (tokio::io::BufReader<tokio::net::TcpStream>, String) {
    use tokio::io::AsyncBufReadExt as _;
    use tokio::io::AsyncWriteExt as _;

    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "PUT /api/v1/crates/new HTTP/1.1\r\nHost: {addr}\r\n{auth}\
         Content-Length: 4\r\nExpect: 100-continue\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    let mut reader = tokio::io::BufReader::new(stream);
    let mut line = String::new();
    let timeout = std::time::Duration::from_secs(60);
    tokio::time::timeout(timeout, reader.read_line(&mut line))
        .await
        .expect("no response")
        .unwrap();
    (reader, line.trim_end().to_string())
}

/// The server reads a limited number of publish bodies at a time (#126).
/// Further publishes get a 503 without their body being read, and a request
/// without the token doesn't count.
#[tokio::test]
async fn publish_bodies_beyond_the_limit_are_not_read() {
    use tokio::io::AsyncBufReadExt as _;
    use tokio::io::AsyncWriteExt as _;

    /// `MAX_BUFFERED_BODIES` in `src/publish_body.rs`.
    const BODIES: usize = 20;

    let (_handle, _reg_root, addr, token) = serve_registry().await;
    let auth = format!("Authorization: Bearer {token}\r\n");

    let mut publishes = Vec::new();
    for _ in 0..BODIES {
        let (publish, status) = start_publish(addr, &auth).await;
        assert_eq!(status, "HTTP/1.1 100 Continue");
        publishes.push(publish);
    }

    let (mut refused, status) = start_publish(addr, &auth).await;
    assert_eq!(status, "HTTP/1.1 503 Service Unavailable");
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        refused.read_line(&mut line).await.unwrap();
        if line.trim_end().is_empty() {
            break;
        }
        headers.push(line.trim_end().to_ascii_lowercase());
    }
    assert!(
        headers.contains(&"retry-after: 5".to_string()),
        "{headers:?}"
    );

    // Refused for the missing token, not for the limit.
    let (_, status) = start_publish(addr, "").await;
    assert_eq!(status, "HTTP/1.1 403 Forbidden");

    // A client that disconnects makes room for another one.
    drop(publishes.pop());
    let (publish, status) = start_publish(addr, &auth).await;
    assert_eq!(status, "HTTP/1.1 100 Continue");
    publishes.push(publish);

    // So does one that is done, here with an invalid publish.
    let mut done = publishes.pop().unwrap();
    done.get_mut().write_all(&[0; 4]).await.unwrap();
    let mut line = String::new();
    while !line.starts_with("HTTP/1.1 400") {
        line.clear();
        assert_ne!(done.read_line(&mut line).await.unwrap(), 0, "no response");
    }
    let (_publish, status) = start_publish(addr, &auth).await;
    assert_eq!(status, "HTTP/1.1 100 Continue");
}

/// Build an in-memory pack tar with the given `(path, content)` entries and
/// the manifest listing them.
fn pack_tar(files: &[(&str, &[u8])]) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let hashes: std::collections::BTreeMap<&str, String> = files
        .iter()
        .map(|(path, data)| (*path, format!("{:x}", Sha256::digest(data))))
        .collect();
    let manifest = serde_json::json!({"format": 1, "files": hashes}).to_string();
    let mut files = files.to_vec();
    files.push(("pack-manifest.json", manifest.as_bytes()));
    raw_pack_tar(&files)
}

/// Build an in-memory tar with exactly the given `(path, content)` entries.
fn raw_pack_tar(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (path, data) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, path, *data).unwrap();
    }
    builder.into_inner().unwrap()
}

/// `PUT /api/load-pack-file` with a pack whose file doesn't match its
/// `.sha256` is rejected with 400 naming the file, and leaves the registry
/// untouched; the intact pack is then accepted (issue #61).
#[tokio::test]
async fn load_pack_file_rejects_corrupt_pack() {
    use sha2::{Digest, Sha256};

    let (_handle, reg_root, addr, token) = serve_registry().await;
    let client = reqwest::Client::new();
    let url = format!("http://{}/api/load-pack-file", addr);

    let init = "rustup/archive/1.26.0/x86_64-unknown-linux-gnu/rustup-init";
    let good: &[u8] = b"rustup-init bytes";
    let sha = format!("{:x}  rustup-init\n", Sha256::digest(good));
    let sha_path = format!("{init}.sha256");
    let history = format!("[versions]\n\"2023-06-01\" = [\"{init}\"]\n");

    let put = |body: Vec<u8>| {
        client
            .put(&url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/x-tar")
            .body(body)
            .send()
    };

    let corrupt = pack_tar(&[
        (init, b"rustup-init bytez"),
        (&sha_path, sha.as_bytes()),
        ("mirror-1.70.0-history.toml", history.as_bytes()),
    ]);
    let response = put(corrupt).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response.text().await.unwrap();
    assert!(body.contains("checksum verification"), "{body}");
    assert!(body.contains(init), "{body}");
    assert!(!reg_root.path().join("rustup").exists());
    assert!(!reg_root.path().join("mirror-1.70.0-history.toml").exists());

    let intact = pack_tar(&[
        (init, good),
        (&sha_path, sha.as_bytes()),
        ("mirror-1.70.0-history.toml", history.as_bytes()),
    ]);
    let response = put(intact).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(std::fs::read(reg_root.path().join(init)).unwrap(), good);
}

/// Download leftovers in a pack sent to `PUT /api/load-pack-file` are
/// neither written to the registry nor served (issue #89).
#[tokio::test]
async fn load_pack_file_skips_download_leftovers() {
    use sha2::{Digest, Sha256};

    let (_handle, reg_root, addr, token) = serve_registry().await;
    let client = reqwest::Client::new();
    let data: &[u8] = b"cargo";
    let sha = format!("{:x}  a.tar.xz\n", Sha256::digest(data));
    let history = "[versions]\n\"2023-06-01\" = [\"dist/2023-06-01/a.tar.xz\", \
                   \"dist/2023-06-01/b.tar.xz\"]\n";
    let leftovers = [
        "dist/2023-06-01/a.tar.xz.part",
        "dist/2023-06-01/a.tar.xz.badsha256",
        "dist/2023-06-01/b.tar.xz.notfound",
    ];
    let mut files: Vec<(&str, &[u8])> = vec![
        ("dist/2023-06-01/a.tar.xz", data),
        ("dist/2023-06-01/a.tar.xz.sha256", sha.as_bytes()),
        ("mirror-1.70.0-history.toml", history.as_bytes()),
    ];
    files.extend(leftovers.map(|path| (path, &b"leftover"[..])));

    let response = client
        .put(format!("http://{addr}/api/load-pack-file"))
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/x-tar")
        .body(pack_tar(&files))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let get = |path: &str| client.get(format!("http://{addr}/{path}")).send();
    let response = get("dist/2023-06-01/a.tar.xz").await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    for path in leftovers {
        assert!(!reg_root.path().join(path).exists(), "{path}");
        let body = get(path).await.unwrap().text().await.unwrap();
        assert_ne!(body, "leftover", "{path} is served");
    }
}

/// The limits given to the server apply to `PUT /api/load-pack-file`: a pack
/// over them gets a 400 naming the option, leaves nothing behind, and the
/// server keeps accepting packs within them (issue #82).
#[tokio::test]
async fn load_pack_file_enforces_unpack_limits() {
    use sha2::{Digest, Sha256};

    let root = tempdir().unwrap();
    let path = root.path().to_owned();
    let listener = get_listener_in_available_port().await;
    let addr = listener.local_addr().unwrap();
    let token_file = path.join("token.txt");
    let token = load_or_generate_token(&token_file).unwrap();
    let _handle = spawn(async move {
        serve_with_limits_and_shutdown(
            &path,
            listener,
            addr,
            &token_file,
            None,
            GitBackendLimits::default(),
            ConnectionLimits::default(),
            UnpackLimits {
                max_total_bytes: 2000,
                max_entry_bytes: 1000,
            },
            std::future::pending(),
            std::time::Duration::from_secs(1),
        )
        .await
        .unwrap()
    });

    let put = |size: usize| {
        let data = vec![b'a'; size];
        let sha = format!("{:x}  a.bin\n", Sha256::digest(&data));
        reqwest::Client::new()
            .put(format!("http://{addr}/api/load-pack-file"))
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/x-tar")
            .body(pack_tar(&[
                ("dist/a.bin.sha256", sha.as_bytes()),
                ("dist/a.bin", &data),
            ]))
            .send()
    };

    let response = put(1001).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response.text().await.unwrap();
    assert!(body.contains("--max-unpacked-entry-size"), "{body}");
    assert!(!root.path().join("dist").exists());
    let leftovers = std::fs::read_dir(root.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.starts_with(".unpack-staging-"))
        .count();
    assert_eq!(leftovers, 0);

    assert_eq!(put(1000).await.unwrap().status(), StatusCode::OK);
    assert!(root.path().join("dist/a.bin").is_file());
}

/// `PUT /api/load-pack-file` rejects a pack without a manifest with a 400
/// naming the option that allows it, and accepts it with that option (#107).
#[tokio::test]
async fn load_pack_file_requires_the_pack_manifest() {
    use sha2::{Digest, Sha256};

    let data: &[u8] = b"cargo";
    let sha = format!("{:x}  a.tar.xz\n", Sha256::digest(data));
    let pack = raw_pack_tar(&[
        ("dist/a.tar.xz", data),
        ("dist/a.tar.xz.sha256", sha.as_bytes()),
    ]);
    for allow_missing_manifest in [false, true] {
        let root = tempdir().unwrap();
        let path = root.path().to_owned();
        let listener = get_listener_in_available_port().await;
        let addr = listener.local_addr().unwrap();
        let token_file = path.join("token.txt");
        let token = load_or_generate_token(&token_file).unwrap();
        let handle = spawn(async move {
            serve_with_limits_and_shutdown(
                &path,
                listener,
                addr,
                &token_file,
                None,
                GitBackendLimits::default(),
                ConnectionLimits::default(),
                UnpackOptions {
                    allow_missing_manifest,
                    ..UnpackOptions::default()
                },
                std::future::pending(),
                std::time::Duration::from_secs(1),
            )
            .await
            .unwrap()
        });
        let response = reqwest::Client::new()
            .put(format!("http://{addr}/api/load-pack-file"))
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/x-tar")
            .body(pack.clone())
            .send()
            .await
            .unwrap();
        if allow_missing_manifest {
            assert_eq!(response.status(), StatusCode::OK);
        } else {
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body = response.text().await.unwrap();
            assert!(body.contains("pack-manifest.json: missing"), "{body}");
            assert!(body.contains("--allow-missing-manifest"), "{body}");
        }
        assert_eq!(
            root.path().join("dist/a.tar.xz").exists(),
            allow_missing_manifest
        );
        handle.abort();
    }
}

/// Read the `yanked` flag of `name`@`vers` from the registry's index.
fn index_yanked(reg_root: &Path, index_rel: &str, vers: &str) -> bool {
    let contents = std::fs::read_to_string(reg_root.join("index").join(index_rel)).unwrap();
    contents
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|entry| entry["vers"] == vers)
        .unwrap_or_else(|| panic!("no index entry for version {vers}"))["yanked"]
        .as_bool()
        .unwrap()
}

/// Whether the index git repository's working tree matches `HEAD`
/// (i.e. every index change has been committed).
fn index_is_clean(reg_root: &Path) -> bool {
    let output = Command::new("git")
        .current_dir(reg_root.join("index"))
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert!(output.status.success());
    output.stdout.is_empty()
}

/// `cargo yank` and `cargo yank --undo` work against the server, flip
/// the index entry's `yanked` flag and commit the change (#53).
#[tokio::test]
async fn cargo_yank_and_undo() {
    let (_handle, reg_root, addr, token) = serve_registry().await;

    let src_root = tempdir().unwrap();
    let src_root = src_root.path();
    let home = setup_cargo_home(src_root, Locator::Socket(addr), &token).unwrap();

    let my_lib = src_root.join("my-lib");
    cargo_init(&home, ["--lib", my_lib.to_str().unwrap()])
        .await
        .unwrap();
    cargo_publish(
        &home,
        [
            "--manifest-path",
            my_lib.join("Cargo.toml").to_str().unwrap(),
        ],
    )
    .await
    .unwrap();
    assert!(!index_yanked(reg_root.path(), "my/-l/my-lib", "0.1.0"));

    cargo(
        &home,
        [
            "yank",
            "my-lib",
            "--version",
            "0.1.0",
            "--registry",
            REGISTRY,
        ],
    )
    .await
    .unwrap();
    assert!(index_yanked(reg_root.path(), "my/-l/my-lib", "0.1.0"));
    assert!(index_is_clean(reg_root.path()));

    // Yanking again is a no-op success.
    cargo(
        &home,
        [
            "yank",
            "my-lib",
            "--version",
            "0.1.0",
            "--registry",
            REGISTRY,
        ],
    )
    .await
    .unwrap();
    assert!(index_yanked(reg_root.path(), "my/-l/my-lib", "0.1.0"));

    cargo(
        &home,
        [
            "yank",
            "my-lib",
            "--version",
            "0.1.0",
            "--undo",
            "--registry",
            REGISTRY,
        ],
    )
    .await
    .unwrap();
    assert!(!index_yanked(reg_root.path(), "my/-l/my-lib", "0.1.0"));
    assert!(index_is_clean(reg_root.path()));
}

/// `cargo search` works against the server over both index protocols,
/// needs no valid token and does not show yanked versions (#3).
#[tokio::test]
async fn cargo_search() {
    let (_handle, _reg_root, addr, token) = serve_registry().await;

    let src_root = tempdir().unwrap();
    let src_root = src_root.path();
    let home = setup_cargo_home(src_root, Locator::Socket(addr), &token).unwrap();

    let my_lib = src_root.join("my-lib");
    cargo_init(&home, ["--lib", my_lib.to_str().unwrap()])
        .await
        .unwrap();
    let manifest = my_lib.join("Cargo.toml");
    for version in ["0.9.0", "0.10.0"] {
        let contents = std::fs::read_to_string(&manifest).unwrap();
        let contents = contents
            .lines()
            .map(|line| match line.starts_with("version = ") {
                true => format!("version = \"{version}\"\n"),
                false => format!("{line}\n"),
            })
            .collect::<String>();
        std::fs::write(&manifest, contents).unwrap();
        // `--locked` needs an up-to-date lock file.
        let _ = std::fs::remove_file(my_lib.join("Cargo.lock"));
        cargo(
            &home,
            [
                "generate-lockfile",
                "--manifest-path",
                manifest.to_str().unwrap(),
            ],
        )
        .await
        .unwrap();
        cargo_publish(&home, ["--manifest-path", manifest.to_str().unwrap()])
            .await
            .unwrap();
    }

    let sparse_root = src_root.join("sparse");
    create_dir(&sparse_root).unwrap();
    let sparse_home =
        setup_cargo_home(&sparse_root, Locator::Sparse(addr), "not-the-real-token").unwrap();

    async fn search(home: &Path, words: &'static [&'static str]) -> String {
        let mut command = Command::new("cargo");
        command
            .env("CARGO_HOME", home)
            .args(["search", "--registry", REGISTRY])
            .args(words);
        let output = tokio::task::spawn_blocking(move || command.output().unwrap())
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    for home in [&home, &sparse_home] {
        for words in [&["MY_lib"][..], &["lib", "my"], &[]] {
            let output = search(home, words).await;
            assert!(
                output.contains("my-lib = \"0.10.0\""),
                "{words:?}: {output}"
            );
        }
        assert_eq!(search(home, &["no-such-crate"]).await.trim(), "");
    }

    let yank = ["yank", "my-lib", "--version", "0.10.0", "--registry"];
    cargo(&home, yank.into_iter().chain([REGISTRY]))
        .await
        .unwrap();
    let output = search(&home, &["my-lib"]).await;
    assert!(output.contains("my-lib = \"0.9.0\""), "{output}");
}

/// The search endpoint is a public read, a malformed query is a 400 in
/// cargo's error format, and other methods and the authenticated publish
/// route next to it behave as before (#3).
#[tokio::test]
async fn search_endpoint_auth_and_errors() {
    let (_handle, _reg_root, addr, _token) = serve_registry().await;
    let client = reqwest::Client::new();
    let url = format!("http://{}/api/v1/crates", addr);

    let response = client.get(format!("{url}?q=x")).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/json");
    let body: serde_json::Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
    assert_eq!(
        body,
        serde_json::json!({"crates": [], "meta": {"total": 0}})
    );

    for query in ["per_page=x", "per_page=-1", "q=a&q=b"] {
        let response = client.get(format!("{url}?{query}")).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
        let body = response.text().await.unwrap();
        assert!(body.contains("invalid query string"), "{query}: {body}");
    }

    let response = client.put(&url).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    let response = client.put(format!("{url}/new")).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

/// Yank/unyank over raw HTTP: `{"ok": true}` on success, 403 without a
/// valid token, and a cargo-format 404 error for an unknown crate or
/// version (#53).
#[tokio::test]
async fn yank_endpoints_auth_and_not_found() {
    let (_handle, _reg_root, addr, token) = serve_registry().await;

    let src_root = tempdir().unwrap();
    let src_root = src_root.path();
    let home = setup_cargo_home(src_root, Locator::Socket(addr), &token).unwrap();
    let my_lib = src_root.join("my-lib");
    cargo_init(&home, ["--lib", my_lib.to_str().unwrap()])
        .await
        .unwrap();
    cargo_publish(
        &home,
        [
            "--manifest-path",
            my_lib.join("Cargo.toml").to_str().unwrap(),
        ],
    )
    .await
    .unwrap();

    let client = reqwest::Client::new();
    let base = format!("http://{}/api/v1/crates", addr);
    let auth = format!("Bearer {}", token);

    // Unauthenticated / wrong token.
    for (method, action) in [(Method::DELETE, "yank"), (Method::PUT, "unyank")] {
        let url = format!("{}/my-lib/0.1.0/{}", base, action);
        let response = client.request(method.clone(), &url).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{url}");
        let response = client
            .request(method, &url)
            .header("Authorization", "Bearer not-the-real-token")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{url}");
    }

    // Success returns `{"ok": true}`.
    for (method, action) in [(Method::DELETE, "yank"), (Method::PUT, "unyank")] {
        let response = client
            .request(method, format!("{}/my-lib/0.1.0/{}", base, action))
            .header("Authorization", &auth)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_str(&response.text().await.unwrap()).unwrap();
        assert_eq!(body, serde_json::json!({"ok": true}));
    }

    // Unknown crate or version: cargo-format 404.
    for path in ["no-such-crate/0.1.0", "my-lib/9.9.9"] {
        let response = client
            .delete(format!("{}/{}/yank", base, path))
            .header("Authorization", &auth)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        let body: serde_json::Value =
            serde_json::from_str(&response.text().await.unwrap()).unwrap();
        let detail = body["errors"][0]["detail"].as_str().unwrap();
        assert!(detail.contains("does not"), "{detail}");
    }

    // Invalid (traversal) version: cargo-format 400.
    let response = client
        .delete(format!("{}/my-lib/..%2f..%2fetc/yank", base))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

/// Check that cargo can publish, resolve and build against the sparse
/// index (`sparse+http://.../index/`, #55).
#[tokio::test]
async fn get_sparse() {
    let (_handle, _root, addr, token) = serve_registry().await;
    test_publish_and_consume(Locator::Sparse(addr), &token).await
}

/// Raw HTTP behavior of the sparse index: config, crate files with
/// validators, 304 revalidation, 404 and traversal rejection, and a
/// yank being visible immediately (#55).
#[tokio::test]
async fn sparse_index_http() {
    let (_handle, reg_root, addr, token) = serve_registry().await;
    std::fs::write(reg_root.path().join("secret.txt"), "s3cret").unwrap();

    let src_root = tempdir().unwrap();
    let src_root = src_root.path();
    let home = setup_cargo_home(src_root, Locator::Sparse(addr), &token).unwrap();
    let my_lib = src_root.join("my-lib");
    cargo_init(&home, ["--lib", my_lib.to_str().unwrap()])
        .await
        .unwrap();
    cargo_publish(
        &home,
        [
            "--manifest-path",
            my_lib.join("Cargo.toml").to_str().unwrap(),
        ],
    )
    .await
    .unwrap();

    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{addr}/index/{path}");

    let config = client.get(url("config.json")).send().await.unwrap();
    assert_eq!(config.status(), 200);
    let config: serde_json::Value = serde_json::from_str(&config.text().await.unwrap()).unwrap();
    assert_eq!(config["api"], format!("http://{addr}"));
    assert_eq!(
        config["dl"],
        format!("http://{addr}/api/v1/crates/{{crate}}/{{version}}/download")
    );

    let response = client.get(url("my/-l/my-lib")).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let etag = response.headers()["etag"].to_str().unwrap().to_string();
    assert!(response.headers().contains_key("last-modified"));
    let body = response.text().await.unwrap();
    let entry: serde_json::Value = serde_json::from_str(body.lines().next().unwrap()).unwrap();
    assert_eq!(entry["name"], "my-lib");
    assert_eq!(entry["yanked"], false);

    let head = client.head(url("my/-l/my-lib")).send().await.unwrap();
    assert_eq!(head.status(), 200);
    assert_eq!(head.headers()["etag"].to_str().unwrap(), etag);

    let not_modified = client
        .get(url("my/-l/my-lib"))
        .header("If-None-Match", &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(not_modified.status(), 304);

    assert_eq!(
        client
            .get(url("se/rd/serde"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    // (`%2e%2e/...` would be normalized away client-side by `url`.)
    for path in [".git/config", "%2E%2E%2Fsecret.txt", "..%2fsecret.txt"] {
        let response = client.get(url(path)).send().await.unwrap();
        assert_eq!(response.status(), 400, "{path}");
        assert!(!response.text().await.unwrap().contains("s3cret"));
    }

    // A yank is visible right away: the old ETag no longer matches.
    cargo(
        &home,
        [
            "yank",
            "my-lib",
            "--version",
            "0.1.0",
            "--registry",
            REGISTRY,
        ],
    )
    .await
    .unwrap();
    let response = client
        .get(url("my/-l/my-lib"))
        .header("If-None-Match", &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let entry: serde_json::Value =
        serde_json::from_str(response.text().await.unwrap().lines().next().unwrap()).unwrap();
    assert_eq!(entry["yanked"], true);
}

/// Write a self-signed certificate for `localhost` and its private key as
/// PEM files into `dir`, returning `(cert_pem, cert_path, key_path)`.
fn self_signed_cert(dir: &Path) -> (String, PathBuf, PathBuf) {
    let rcgen::CertifiedKey { cert, key_pair } =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let cert_pem = cert.pem();
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    std::fs::write(&cert_path, &cert_pem).unwrap();
    std::fs::write(&key_path, key_pair.serialize_pem()).unwrap();
    (cert_pem, cert_path, key_path)
}

/// With `--tls-cert`/`--tls-key` the server terminates TLS itself (now via
/// rustls 0.23 instead of warp 0.3's built-in TLS, #57): HTTPS requests
/// are served, the default public URL is `https://`, and plain HTTP on
/// the same port is not.
#[tokio::test]
async fn tls_serving() {
    let root = tempdir().unwrap();
    let path = root.path().to_owned();
    let (cert_pem, cert_path, key_path) = self_signed_cert(&path);
    let listener = get_listener_in_available_port().await;
    let port = listener.local_addr().unwrap().port();
    let token_file = path.join("token.txt");
    let token = load_or_generate_token(&token_file).unwrap();
    let public_url = PublicUrl::from_socket_addr(&listener.local_addr().unwrap(), true);

    let server_path = path.clone();
    let _handle = spawn(async move {
        serve(
            &server_path,
            listener,
            public_url,
            &token_file,
            Some((cert_path, key_path)),
        )
        .await
        .unwrap()
    });

    let client = reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_pem(cert_pem.as_bytes()).unwrap())
        .build()
        .unwrap();
    let base = format!("https://localhost:{port}");

    let me = client.get(format!("{base}/me")).send().await.unwrap();
    assert_eq!(me.status(), StatusCode::OK);
    let body = me.text().await.unwrap();
    assert!(!body.contains(&token));
    assert!(body.contains(&format!(
        "index = \"sparse+https://127.0.0.1:{port}/index/\""
    )));

    let config = client
        .get(format!("{base}/index/config.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(config.status(), StatusCode::OK);
    let config: serde_json::Value = serde_json::from_str(&config.text().await.unwrap()).unwrap();
    assert_eq!(config["api"], format!("https://127.0.0.1:{port}"));

    // Auth filters and cargo-style JSON errors behave as over plain HTTP.
    let publish = client
        .put(format!("{base}/api/v1/crates/new"))
        .send()
        .await
        .unwrap();
    assert_eq!(publish.status(), StatusCode::FORBIDDEN);
    let errors: serde_json::Value = serde_json::from_str(&publish.text().await.unwrap()).unwrap();
    assert!(errors["errors"][0]["detail"].is_string());

    // HTTP/2 is served over TLS as well.
    let h2 = reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_pem(cert_pem.as_bytes()).unwrap())
        .http2_prior_knowledge()
        .build()
        .unwrap()
        .get(format!("{base}/index/config.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(h2.status(), StatusCode::OK);
    assert_eq!(h2.version(), reqwest::Version::HTTP_2);

    // Plain HTTP against the TLS port gets no HTTP response.
    let plain = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{port}/me"))
        .send()
        .await;
    assert!(
        plain.is_err(),
        "plain HTTP must not be served on the TLS port"
    );
}

/// An unusable TLS key makes `serve()` fail up front with an error rather
/// than panicking or serving without TLS.
#[tokio::test]
async fn tls_invalid_key_is_an_error() {
    let root = tempdir().unwrap();
    let path = root.path().to_owned();
    let (_cert_pem, cert_path, key_path) = self_signed_cert(&path);
    std::fs::write(&key_path, "not a key").unwrap();
    let listener = get_listener_in_available_port().await;
    let token_file = path.join("token.txt");
    let addr = listener.local_addr().unwrap();

    let result = serve(
        &path,
        listener,
        addr,
        &token_file,
        Some((cert_path, key_path)),
    )
    .await;
    let err = result.expect_err("serve must reject an invalid TLS key");
    assert!(format!("{err:#}").contains("private key"), "{err:#}");
}

/// Send a raw HTTP/1.1 request head (no body) and return the response
/// status line.
async fn raw_request_status(addr: SocketAddr, head: &str) -> String {
    use tokio::io::AsyncBufReadExt as _;
    use tokio::io::AsyncWriteExt as _;

    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(head.as_bytes()).await.unwrap();
    let mut reader = tokio::io::BufReader::new(stream);
    let mut status = String::new();
    reader.read_line(&mut status).await.unwrap();
    status.trim_end().to_string()
}

/// The body-size caps on `/api/load-pack-file` and publish still reject an
/// oversized `Content-Length` with 413 before any of the body is read,
/// after the move to warp 0.4 / hyper 1.x (#57).
#[tokio::test]
async fn oversized_uploads_are_rejected_before_reading_body() {
    let (_handle, _reg_root, addr, token) = serve_registry().await;

    // 2 GiB > the 1 GiB pack-file cap; the body is never sent.
    let status = raw_request_status(
        addr,
        &format!(
            "PUT /api/load-pack-file HTTP/1.1\r\nHost: {addr}\r\n\
             Authorization: Bearer {token}\r\nContent-Type: application/x-tar\r\n\
             Content-Length: 2147483648\r\n\r\n"
        ),
    )
    .await;
    assert!(status.starts_with("HTTP/1.1 413"), "{status}");

    // 30 MiB > the 20 MiB publish cap.
    let status = raw_request_status(
        addr,
        &format!(
            "PUT /api/v1/crates/new HTTP/1.1\r\nHost: {addr}\r\n\
             Authorization: Bearer {token}\r\nContent-Length: 31457280\r\n\r\n"
        ),
    )
    .await;
    assert!(status.starts_with("HTTP/1.1 413"), "{status}");
}

/// The temp files of pack uploads in the registry root.
fn pack_uploads(root: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_str().unwrap();
            name.starts_with(".pack-upload-")
        })
        .collect()
}

/// Poll `condition` until it holds; panic with `what` after 20 seconds.
async fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let start = std::time::Instant::now();
    while !condition() {
        assert!(start.elapsed().as_secs() < 20, "timed out: {what}");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

/// A pack upload is written to the registry's file system while it is being
/// received, and removed if the client disconnects (#123).
#[tokio::test]
async fn pack_upload_is_streamed_and_removed_on_disconnect() {
    use tokio::io::AsyncWriteExt as _;

    let (_handle, reg_root, addr, token) = serve_registry().await;
    let root = reg_root.path();
    let auth = format!("Authorization: Bearer {token}");
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "PUT /api/load-pack-file HTTP/1.1\r\nHost: {addr}\r\n{auth}\r\n\
         Content-Type: application/x-tar\r\nContent-Length: 3000\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    for received in [1000, 2000] {
        stream.write_all(&[7; 1000]).await.unwrap();
        wait_until("the data sent so far must be on disk", || {
            pack_uploads(root)
                .iter()
                .any(|path| std::fs::metadata(path).is_ok_and(|m| m.len() == received))
        })
        .await;
    }

    drop(stream);
    wait_until("the upload must be removed", || {
        pack_uploads(root).is_empty()
    })
    .await;
}

/// The temp file of a pack upload is gone once the response is there, for an
/// accepted pack and for a rejected one (#123).
#[tokio::test]
async fn pack_upload_is_removed_after_unpacking() {
    use sha2::{Digest, Sha256};

    let (_handle, reg_root, addr, token) = serve_registry().await;
    let client = reqwest::Client::new();
    let data: &[u8] = b"cargo";
    let sha = format!("{:x}  a.tar.xz\n", Sha256::digest(data));
    let pack = pack_tar(&[
        ("dist/a.tar.xz", data),
        ("dist/a.tar.xz.sha256", sha.as_bytes()),
    ]);
    for (body, content_type, status) in [
        (vec![7; 5000], "application/x-tar", StatusCode::BAD_REQUEST),
        (pack.clone(), "text/plain", StatusCode::BAD_REQUEST),
        (pack, "application/x-tar", StatusCode::OK),
    ] {
        let response = client
            .put(format!("http://{addr}/api/load-pack-file"))
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", content_type)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert!(pack_uploads(reg_root.path()).is_empty());
    }
    assert_eq!(
        std::fs::read(reg_root.path().join("dist/a.tar.xz")).unwrap(),
        data
    );
}

/// Pack uploads without a valid token or without a `Content-Length` (chunked,
/// here announcing a 2 GiB chunk) are refused before anything is stored: the
/// response arrives although the body is never sent (#123).
#[tokio::test]
async fn refused_pack_uploads_are_not_stored() {
    let (_handle, reg_root, addr, token) = serve_registry().await;
    let chunked = "Transfer-Encoding: chunked\r\n\r\n80000000\r\nxxxx";
    for (token, rest, expected) in [
        ("wrong", "Content-Length: 1000\r\n\r\nxxxx", "403"),
        ("wrong", chunked, "403"),
        (token.as_str(), chunked, "405"),
    ] {
        let auth = format!("Authorization: Bearer {token}");
        let request = format!(
            "PUT /api/load-pack-file HTTP/1.1\r\nHost: {addr}\r\n{auth}\r\n\
             Content-Type: application/x-tar\r\n{rest}"
        );
        let response = raw_request_status(addr, &request);
        let status = tokio::time::timeout(std::time::Duration::from_secs(20), response)
            .await
            .expect("the server waits for the body");
        assert!(
            status.starts_with(&format!("HTTP/1.1 {expected}")),
            "{status}"
        );
        assert!(pack_uploads(reg_root.path()).is_empty());
    }
}

/// An upload that a killed server left behind is removed on startup (#123).
#[tokio::test]
async fn stale_pack_upload_is_removed_on_startup() {
    let root = tempdir().unwrap();
    let path = root.path().to_owned();
    std::fs::write(path.join(".pack-upload-stale"), "x").unwrap();
    let listener = get_listener_in_available_port().await;
    let addr = listener.local_addr().unwrap();
    let token_file = path.join("token.txt");
    let _handle = spawn(async move {
        serve(&path, listener, addr, &token_file, None)
            .await
            .unwrap()
    });
    wait_until("the stale upload must be removed", || {
        pack_uploads(root.path()).is_empty()
    })
    .await;
}

/// The git index is served through `git http-backend` with limits (#67):
/// a normal `git clone` works, an oversize body is rejected with 413 and a
/// client stalling mid-body is cut off with 408 at the timeout.
#[tokio::test]
async fn git_index_clone_and_limits() {
    let root = tempdir().unwrap();
    let path = root.path().to_owned();
    let listener = get_listener_in_available_port().await;
    let addr = listener.local_addr().unwrap();
    let token_file = path.join("token.txt");
    let limits = GitBackendLimits {
        max_concurrent: 2,
        max_concurrent_per_ip: 2,
        max_body_bytes: 64 * 1024,
        timeout: std::time::Duration::from_secs(5),
    };

    let server_path = path.clone();
    let _handle = spawn(async move {
        serve_with_git_limits(&server_path, listener, addr, &token_file, None, limits)
            .await
            .unwrap()
    });
    // `/me` answering means the server is up.
    reqwest::get(format!("http://{addr}/me"))
        .await
        .expect("failed to fetch /me");

    let clone_dir = path.join("clone");
    let url = format!("http://{addr}/git/index");
    let dir = clone_dir.clone();
    let output = tokio::task::spawn_blocking(move || {
        Command::new("git")
            .args(["clone", "--quiet", &url])
            .arg(&dir)
            .output()
    })
    .await
    .unwrap()
    .unwrap();
    assert!(
        output.status.success(),
        "git clone failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(clone_dir.join("config.json").exists());

    // 1 MiB > the 64 KiB limit; the body is never sent.
    let status = raw_request_status(
        addr,
        &format!(
            "POST /git/index/git-upload-pack HTTP/1.1\r\nHost: {addr}\r\n\
             Content-Type: application/x-git-upload-pack-request\r\n\
             Content-Length: 1048576\r\n\r\n"
        ),
    )
    .await;
    assert!(status.starts_with("HTTP/1.1 413"), "{status}");

    // Announce a body but never send it: cut off at the 5s timeout.
    let start = std::time::Instant::now();
    let status = raw_request_status(
        addr,
        &format!(
            "POST /git/index/git-upload-pack HTTP/1.1\r\nHost: {addr}\r\n\
             Content-Type: application/x-git-upload-pack-request\r\n\
             Content-Length: 100\r\n\r\n"
        ),
    )
    .await;
    assert!(status.starts_with("HTTP/1.1 408"), "{status}");
    assert!(start.elapsed() < std::time::Duration::from_secs(15));
}

/// Plain-HTTP connections accept HTTP/2 with prior knowledge (h2c), as
/// hyper 0.14's server did.
#[tokio::test]
async fn h2c_prior_knowledge_is_served() {
    let (_handle, _reg_root, addr, _token) = serve_registry().await;
    let response = reqwest::Client::builder()
        .http2_prior_knowledge()
        .build()
        .unwrap()
        .get(format!("http://{addr}/index/config.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.version(), reqwest::Version::HTTP_2);
}

// ---- Issue #63: crates carried in pack files ----

/// Build a real `.crate` for a tiny library `name`@0.1.0 exporting
/// `packed_fn`, with `cargo package`. Returns its bytes.
async fn build_crate_file(home: &Path, dir: &Path, name: &str) -> Vec<u8> {
    let lib = dir.join(name);
    cargo(
        home,
        [
            "init",
            "--vcs",
            "none",
            "--lib",
            "--name",
            name,
            lib.to_str().unwrap(),
        ],
    )
    .await
    .unwrap();
    std::fs::write(lib.join("src").join("lib.rs"), "pub fn packed_fn() {}\n").unwrap();
    let target = dir.join(format!("{name}-target"));
    let lib_manifest = lib.join("Cargo.toml");
    let home = home.to_path_buf();
    let status = tokio::task::spawn_blocking({
        let target = target.clone();
        move || {
            Command::new("cargo")
                .env("CARGO_HOME", &home)
                .env("CARGO_TARGET_DIR", &target)
                .args(["package", "--no-verify", "--allow-dirty", "--manifest-path"])
                .arg(&lib_manifest)
                .status()
                .unwrap()
        }
    })
    .await
    .unwrap();
    assert!(status.success(), "cargo package failed");
    std::fs::read(target.join("package").join(format!("{name}-0.1.0.crate"))).unwrap()
}

/// A pack carrying `name`@0.1.0 (`crate_data`) and its index entry, in the
/// `crates-pack/` layout `crates-registry pack --crates-lockfile` writes.
fn crate_pack_tar(name: &str, crate_data: &[u8]) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let entry = serde_json::json!({
        "name": name, "vers": "0.1.0", "deps": [],
        "cksum": format!("{:x}", Sha256::digest(crate_data)),
        "features": {}, "yanked": false, "links": null,
    })
    .to_string();
    // Names of 4+ characters: `<ab>/<cd>/<name>`.
    let prefix = format!("{}/{}", &name[..2], &name[2..4]);
    let index_path = format!("crates-pack/index/{prefix}/{name}");
    let crate_path = format!("crates-pack/crates/{prefix}/{name}-0.1.0.crate");
    pack_tar(&[
        (index_path.as_str(), entry.as_bytes()),
        (crate_path.as_str(), crate_data),
    ])
}

/// A binary crate depending on `name` from the test registry; `cargo
/// check` must resolve and download it.
async fn consume_packed_crate(home: &Path, dir: &Path, name: &str) {
    let my_bin = dir.join("consumer");
    let cargo_toml = my_bin.join("Cargo.toml");
    cargo_init(home, ["--bin", my_bin.to_str().unwrap()])
        .await
        .unwrap();
    append(
        &cargo_toml,
        format!("{name} = {{ version = \"0.1.0\", registry = \"{REGISTRY}\" }}\n"),
    )
    .unwrap();
    std::fs::write(
        my_bin.join("src").join("main.rs"),
        format!("fn main() {{ {}::packed_fn(); }}\n", name.replace('-', "_")),
    )
    .unwrap();
    cargo(
        home,
        ["check", "--manifest-path", cargo_toml.to_str().unwrap()],
    )
    .await
    .unwrap();
}

/// `PUT /api/load-pack-file` with crates makes them resolvable and
/// downloadable by cargo over the sparse index; re-uploading the same pack
/// changes nothing.
#[tokio::test]
async fn load_pack_file_with_crates_is_consumable_over_sparse() {
    let (_handle, reg_root, addr, token) = serve_registry().await;
    let src_root = tempdir().unwrap();
    let src_root = src_root.path();
    let home = setup_cargo_home(src_root, Locator::Sparse(addr), &token).unwrap();
    let data = build_crate_file(&home, src_root, "packed-lib").await;
    let tar = crate_pack_tar("packed-lib", &data);

    let client = reqwest::Client::new();
    let put = |body: Vec<u8>| {
        client
            .put(format!("http://{addr}/api/load-pack-file"))
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/x-tar")
            .body(body)
            .send()
    };
    let response = put(tar.clone()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        index_is_clean(reg_root.path()),
        "unpacked crate not committed"
    );

    consume_packed_crate(&home, src_root, "packed-lib").await;

    // Idempotent: the same pack again is rejected as already present and
    // the index entry is not duplicated.
    let response = put(tar).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response.text().await.unwrap();
    assert!(body.contains("already exist"), "{body}");
    let index = std::fs::read_to_string(reg_root.path().join("index/pa/ck/packed-lib")).unwrap();
    assert_eq!(index.lines().count(), 1, "{index}");

    // A corrupt crate is rejected with 400 and nothing is added.
    let mut bad = data.clone();
    bad[100] ^= 0x01;
    let tar = crate_pack_tar("other-lib", &data);
    let corrupt = {
        // `other-lib`'s index entry, but the crate bytes flipped.
        let mut archive = tar::Archive::new(tar.as_slice());
        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            if path == "pack-manifest.json" {
                continue; // `pack_tar` writes a new one.
            }
            let mut buf = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut buf).unwrap();
            files.push((
                path.clone(),
                if path.ends_with(".crate") {
                    bad.clone()
                } else {
                    buf
                },
            ));
        }
        let refs: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(p, d)| (p.as_str(), d.as_slice()))
            .collect();
        pack_tar(&refs)
    };
    let response = put(corrupt).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response.text().await.unwrap();
    assert!(body.contains("SHA-256 mismatch"), "{body}");
    assert!(!reg_root.path().join("index/ot").exists());
    assert!(!reg_root.path().join("crates/ot").exists());
}

/// `crates-registry unpack` into a fresh registry, then `serve`: the
/// crates are consumable over the git index (and `config.json` is written
/// on startup).
#[tokio::test]
async fn cli_unpack_with_crates_then_serve_is_consumable_over_git() {
    let src_root = tempdir().unwrap();
    let src_root = src_root.path();

    let root = tempdir().unwrap();
    let pack_file = src_root.join("pack.tar");
    let listener = get_listener_in_available_port().await;
    let addr = listener.local_addr().unwrap();
    let token_file = root.path().join("token.txt");
    let token = load_or_generate_token(&token_file).unwrap();
    let home = setup_cargo_home(src_root, Locator::Socket(addr), &token).unwrap();

    let data = build_crate_file(&home, src_root, "cli-packed").await;
    std::fs::write(&pack_file, crate_pack_tar("cli-packed", &data)).unwrap();
    unpack(&pack_file, root.path()).await.unwrap();
    assert!(root
        .path()
        .join("crates/cl/i-/cli-packed-0.1.0.crate")
        .is_file());

    let path = root.path().to_owned();
    let _handle = spawn(async move {
        serve(&path, listener, addr, &token_file, None)
            .await
            .unwrap()
    });
    consume_packed_crate(&home, src_root, "cli-packed").await;
    assert!(index_is_clean(root.path()));
}

// ---- Issue #79: connection limits ----

/// Serve a registry with the given connection limits. Returns the
/// temp-dir guard (keep it alive) and the address.
async fn serve_registry_with_limits(
    limits: ConnectionLimits,
) -> (JoinHandle<()>, tempfile::TempDir, SocketAddr) {
    let root = tempdir().unwrap();
    let path = root.path().to_owned();
    let listener = get_listener_in_available_port().await;
    let addr = listener.local_addr().unwrap();
    let token_file = path.join("token.txt");
    let handle = spawn(async move {
        serve_with_limits_and_shutdown(
            &path,
            listener,
            addr,
            &token_file,
            None,
            GitBackendLimits::default(),
            limits,
            UnpackLimits::default(),
            std::future::pending(),
            std::time::Duration::from_secs(1),
        )
        .await
        .unwrap()
    });
    // `/me` answering means the server is up (this connection is closed
    // again when the client is dropped).
    reqwest::get(format!("http://{addr}/me"))
        .await
        .expect("failed to fetch /me");
    (handle, root, addr)
}

/// Send `GET /me` on an HTTP/1.1 keep-alive connection and return the
/// response status line, or `None` if the server closed (or reset) the
/// connection instead of answering. The response body is consumed so the
/// connection can be reused.
async fn http1_get_me(stream: &mut tokio::net::TcpStream) -> Option<String> {
    use tokio::io::AsyncReadExt as _;
    use tokio::io::AsyncWriteExt as _;

    if stream
        .write_all(b"GET /me HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .is_err()
    {
        return None;
    }
    let mut response = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = match stream.read(&mut buf).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => n,
        };
        response.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&response);
        let Some(head_end) = text.find("\r\n\r\n") else {
            continue;
        };
        let content_length = text[..head_end]
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())?
            })
            .expect("response without Content-Length");
        if response.len() >= head_end + 4 + content_length {
            return Some(text.lines().next().unwrap().to_string());
        }
    }
}

/// The connection cap is enforced (connections beyond it are closed
/// without an answer) and a slot is released when a connection closes,
/// while the open connections keep working.
#[tokio::test]
async fn connection_cap_is_enforced_and_released() {
    use std::time::{Duration, Instant};

    let (_handle, _root, addr) = serve_registry_with_limits(ConnectionLimits {
        max_connections: 2,
        ..ConnectionLimits::default()
    })
    .await;

    // Wait for the slot of `serve_registry_with_limits`' probe connection
    // to be released, then fill both slots.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut first = loop {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        if let Some(status) = http1_get_me(&mut stream).await {
            assert!(status.starts_with("HTTP/1.1 200"), "{status}");
            break stream;
        }
        assert!(
            Instant::now() < deadline,
            "server never accepted a connection"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let mut second = loop {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        if let Some(status) = http1_get_me(&mut stream).await {
            assert!(status.starts_with("HTTP/1.1 200"), "{status}");
            break stream;
        }
        assert!(Instant::now() < deadline, "second slot was never released");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    // Both slots are taken: a third connection is closed without answer.
    for _ in 0..3 {
        let mut third = tokio::net::TcpStream::connect(addr).await.unwrap();
        let status = tokio::time::timeout(Duration::from_secs(5), http1_get_me(&mut third))
            .await
            .expect("over-cap connection was neither answered nor closed");
        assert_eq!(status, None, "connection over the cap was served");
    }

    // The open connections are unaffected.
    assert!(http1_get_me(&mut first)
        .await
        .unwrap()
        .starts_with("HTTP/1.1 200"));
    assert!(http1_get_me(&mut second)
        .await
        .unwrap()
        .starts_with("HTTP/1.1 200"));

    // Closing one releases its slot for a new connection.
    drop(first);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        if let Some(status) = http1_get_me(&mut stream).await {
            assert!(status.starts_with("HTTP/1.1 200"), "{status}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "slot not released after a connection closed"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(http1_get_me(&mut second)
        .await
        .unwrap()
        .starts_with("HTTP/1.1 200"));
}

/// An HTTP/2 peer that goes silent (never acknowledges the server's
/// keep-alive PINGs) has its connection closed after the keep-alive
/// timeout, instead of holding it forever.
#[tokio::test]
async fn unresponsive_h2_connection_is_closed_by_keep_alive() {
    use std::time::{Duration, Instant};
    use tokio::io::AsyncReadExt as _;
    use tokio::io::AsyncWriteExt as _;

    const PING: u8 = 0x6;
    const ACK: u8 = 0x1;

    let (_handle, _root, addr) = serve_registry_with_limits(ConnectionLimits {
        http2_keep_alive_interval: Duration::from_secs(1),
        http2_keep_alive_timeout: Duration::from_secs(1),
        ..ConnectionLimits::default()
    })
    .await;

    // h2c prior knowledge: client preface plus an empty SETTINGS frame,
    // then silence. We keep reading (so the server can write) but never
    // answer anything.
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\x00\x00\x00\x04\x00\x00\x00\x00\x00")
        .await
        .unwrap();
    let start = Instant::now();

    let mut received = Vec::new();
    let mut buf = [0u8; 4096];
    let closed = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => received.extend_from_slice(&buf[..n]),
            }
        }
    })
    .await;
    assert!(
        closed.is_ok(),
        "silent HTTP/2 connection was not closed by the server"
    );
    // Closed by keep-alive, not by something else right away.
    assert!(
        start.elapsed() >= Duration::from_secs(1),
        "{:?}",
        start.elapsed()
    );

    // The server sent a keep-alive PING (not an ACK of ours: we sent none).
    let mut frames = &received[..];
    let mut saw_ping = false;
    while frames.len() >= 9 {
        let len =
            usize::from(frames[0]) << 16 | usize::from(frames[1]) << 8 | usize::from(frames[2]);
        let (kind, flags) = (frames[3], frames[4]);
        saw_ping |= kind == PING && flags & ACK == 0;
        frames = &frames[(9 + len).min(frames.len())..];
    }
    assert!(saw_ping, "server sent no keep-alive PING: {received:?}");
}

/// Read one HTTP/2 frame: `(type, flags, payload)`, or `None` once the
/// connection is closed.
async fn read_h2_frame(stream: &mut tokio::net::TcpStream) -> Option<(u8, u8, Vec<u8>)> {
    use tokio::io::AsyncReadExt as _;

    let mut header = [0u8; 9];
    stream.read_exact(&mut header).await.ok()?;
    let len = usize::from(header[0]) << 16 | usize::from(header[1]) << 8 | usize::from(header[2]);
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).await.ok()?;
    Some((header[3], header[4], payload))
}

/// An HTTP/2 peer that does acknowledge the keep-alive PINGs keeps its
/// connection across many keep-alive intervals (normal clients are not
/// affected).
#[tokio::test]
async fn responsive_h2_connection_survives_keep_alive() {
    use std::time::{Duration, Instant};
    use tokio::io::AsyncWriteExt as _;

    const PING: u8 = 0x6;
    const ACK: u8 = 0x1;

    let (_handle, _root, addr) = serve_registry_with_limits(ConnectionLimits {
        http2_keep_alive_interval: Duration::from_millis(300),
        http2_keep_alive_timeout: Duration::from_millis(300),
        ..ConnectionLimits::default()
    })
    .await;

    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\x00\x00\x00\x04\x00\x00\x00\x00\x00")
        .await
        .unwrap();
    let end = Instant::now() + Duration::from_secs(3);
    let mut pings = 0;
    loop {
        let frame = match tokio::time::timeout_at(end.into(), read_h2_frame(&mut stream)).await {
            Err(_) => break,
            Ok(frame) => frame,
        };
        let (kind, flags, payload) =
            frame.expect("server closed an HTTP/2 connection that answered its PINGs");
        if kind == PING && flags & ACK == 0 {
            pings += 1;
            let mut ack = vec![0, 0, 8, PING, ACK, 0, 0, 0, 0];
            ack.extend_from_slice(&payload);
            stream.write_all(&ack).await.unwrap();
        }
    }
    // Keep-alive was really exercised, several times.
    assert!(pings >= 3, "only {pings} keep-alive PING(s) in 3s");
}

// ---- Issue #124: limits per client address ----

/// Connect to `addr` from the loopback address `from` (Linux accepts all of
/// 127.0.0.0/8 without configuration).
#[cfg(target_os = "linux")]
async fn connect_from(from: [u8; 4], addr: SocketAddr) -> tokio::net::TcpStream {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind(SocketAddr::from((from, 0))).unwrap();
    socket.connect(addr).await.unwrap()
}

/// While one address is at its connection cap, further connections from it
/// are closed but another address is still served.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn connection_cap_per_ip_leaves_room_for_others() {
    use std::time::Duration;

    let (_handle, _root, addr) = serve_registry_with_limits(ConnectionLimits {
        max_connections: 10,
        max_connections_per_ip: 2,
        ..ConnectionLimits::default()
    })
    .await;

    // Not 127.0.0.1, which the readiness probe may still be connected from.
    let greedy = [127, 0, 0, 2];
    let mut open = Vec::new();
    for _ in 0..2 {
        let mut stream = connect_from(greedy, addr).await;
        assert!(http1_get_me(&mut stream).await.unwrap().contains("200"));
        open.push(stream);
    }
    for _ in 0..3 {
        let mut stream = connect_from(greedy, addr).await;
        let status = tokio::time::timeout(Duration::from_secs(5), http1_get_me(&mut stream))
            .await
            .expect("over-cap connection was neither answered nor closed");
        assert_eq!(status, None, "connection over the cap was served");
    }

    let mut other = connect_from([127, 0, 0, 3], addr).await;
    assert!(http1_get_me(&mut other).await.unwrap().contains("200"));
    // The first address' open connections still work, and closing one makes
    // room for a new one.
    assert!(http1_get_me(&mut open[0]).await.unwrap().contains("200"));
    open.pop();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let mut stream = connect_from(greedy, addr).await;
            if http1_get_me(&mut stream).await.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("slot not released after a connection closed");
}

/// While one address is at its `/git/index` cap, it gets 503 but another
/// address is still served.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn git_cap_per_ip_leaves_room_for_others() {
    use std::time::Duration;
    use tokio::io::AsyncReadExt as _;
    use tokio::io::AsyncWriteExt as _;

    let root = tempdir().unwrap();
    let path = root.path().to_owned();
    let listener = get_listener_in_available_port().await;
    let addr = listener.local_addr().unwrap();
    let token_file = path.join("token.txt");
    let _handle = spawn(async move {
        let limits = GitBackendLimits {
            max_concurrent: 4,
            max_concurrent_per_ip: 1,
            ..GitBackendLimits::default()
        };
        serve_with_git_limits(&path, listener, addr, &token_file, None, limits)
            .await
            .unwrap()
    });

    // Announces a body and never sends it. `100 Continue` shows that the
    // server is waiting for the body, i.e. that the request holds its slot.
    let mut stalled = connect_from([127, 0, 0, 2], addr).await;
    stalled
        .write_all(
            b"POST /git/index/git-upload-pack HTTP/1.1\r\nHost: x\r\n\
              Content-Type: application/x-git-upload-pack-request\r\n\
              Expect: 100-continue\r\nContent-Length: 100\r\n\r\n",
        )
        .await
        .unwrap();
    let mut interim = [0u8; 12];
    tokio::time::timeout(Duration::from_secs(20), stalled.read_exact(&mut interim))
        .await
        .expect("no interim response")
        .unwrap();
    assert_eq!(&interim, b"HTTP/1.1 100");

    let info_refs = |from| async move {
        let mut stream = connect_from(from, addr).await;
        stream
            .write_all(
                b"GET /git/index/info/refs?service=git-upload-pack HTTP/1.1\r\n\
                  Host: x\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        String::from_utf8_lossy(&response).into_owned()
    };
    let refused = info_refs([127, 0, 0, 2]).await;
    assert!(refused.starts_with("HTTP/1.1 503"), "{refused}");
    let served = info_refs([127, 0, 0, 3]).await;
    assert!(served.starts_with("HTTP/1.1 200"), "{served}");
}

/// An HTTP/2 client that answers PINGs but sends no requests is closed with
/// GOAWAY after the idle timeout.
#[tokio::test]
async fn idle_h2_connection_is_closed_with_goaway() {
    use std::time::{Duration, Instant};
    use tokio::io::AsyncWriteExt as _;

    const PING: u8 = 0x6;
    const GOAWAY: u8 = 0x7;
    const ACK: u8 = 0x1;

    let (_handle, _root, addr) = serve_registry_with_limits(ConnectionLimits {
        http2_keep_alive_interval: Duration::from_millis(300),
        http2_idle_timeout: Duration::from_secs(1),
        ..ConnectionLimits::default()
    })
    .await;

    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let start = Instant::now();
    stream
        .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\x00\x00\x00\x04\x00\x00\x00\x00\x00")
        .await
        .unwrap();
    let mut goaway = false;
    tokio::time::timeout(Duration::from_secs(15), async {
        while let Some((kind, flags, payload)) = read_h2_frame(&mut stream).await {
            goaway |= kind == GOAWAY;
            if kind == PING && flags & ACK == 0 {
                let mut ack = vec![0, 0, 8, PING, ACK, 0, 0, 0, 0];
                ack.extend_from_slice(&payload);
                // The server may already have closed the connection.
                let _ = stream.write_all(&ack).await;
            }
        }
    })
    .await
    .expect("idle HTTP/2 connection was not closed");
    assert!(goaway, "connection closed without GOAWAY");
    assert!(
        start.elapsed() >= Duration::from_millis(900),
        "{:?}",
        start.elapsed()
    );
}
