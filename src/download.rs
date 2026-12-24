use reqwest::header::{HeaderValue, USER_AGENT};
use reqwest::Client;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::{fs, io};
use thiserror::Error;
use tokio::io::AsyncReadExt;
use tracing::warn;

#[derive(Error, Debug)]
pub enum DownloadError {
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
    #[error("HTTP download error: {0}")]
    Download(#[from] reqwest::Error),
    #[error("Mismatched hash - expected '{expected}', got '{actual}'")]
    MismatchedHash { expected: String, actual: String },
    #[error("HTTP not found. Status: {status}, URL: {url}, data: {data}")]
    NotFound {
        status: u16,
        url: String,
        data: String,
    },
    #[error("HTTP error. Status: {status}, URL: {url}")]
    HttpStatus { status: u16, url: String },
    #[error("Invalid .sha256 file at {url}: {reason}")]
    InvalidSha256File { url: String, reason: String },
}

/// Length of a hex-encoded SHA-256 digest.
const SHA256_HEX_LEN: usize = 64;
/// Max bytes of an error body kept in `DownloadError::NotFound::data`.
const MAX_ERROR_BODY_LEN: usize = 1024;
/// Max size of a `.sha256` sidecar body (a hash plus a file name).
const MAX_SHA256_FILE_LEN: usize = 4096;

/// Download a URL and return it as a string.
pub async fn download_string(
    from: &str,
    user_agent: &HeaderValue,
) -> Result<String, DownloadError> {
    let client = Client::new();

    Ok(client
        .get(from)
        .header(USER_AGENT, user_agent)
        .send()
        .await?
        .text()
        .await?)
}

/// Append a string to a path.
pub fn append_to_path(path: &Path, suffix: &str) -> PathBuf {
    let mut new_path = path.as_os_str().to_os_string();
    new_path.push(suffix);
    PathBuf::from(new_path)
}

/// Write a string to a file, creating directories if needed.
pub fn write_file_create_dir(path: &Path, contents: &str) -> Result<(), DownloadError> {
    let mut res = fs::write(path, contents);

    if let Err(e) = &res {
        if e.kind() == io::ErrorKind::NotFound {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            res = fs::write(path, contents);
        }
    }

    Ok(res?)
}

/// Create a file, creating directories if needed.
pub fn create_file_create_dir(path: &Path) -> Result<File, DownloadError> {
    let mut file_res = File::create(path);
    if let Err(e) = &file_res {
        if e.kind() == io::ErrorKind::NotFound {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            file_res = File::create(path);
        }
    }

    Ok(file_res?)
}

pub fn move_if_exists(from: &Path, to: &Path) -> Result<(), DownloadError> {
    if from.exists() {
        fs::rename(from, to)?;
    }
    Ok(())
}

pub fn move_if_exists_with_sha256(from: &Path, to: &Path) -> Result<(), DownloadError> {
    let sha256_from_path = append_to_path(from, ".sha256");
    let sha256_to_path = append_to_path(to, ".sha256");
    move_if_exists(&sha256_from_path, &sha256_to_path)?;
    move_if_exists(from, to)?;
    Ok(())
}

/// Copy a file and its .sha256, creating `to`'s directory if it doesn't exist.
/// Fails if the source .sha256 does not exist.
pub fn copy_file_create_dir_with_sha256(from: &Path, to: &Path) -> Result<(), DownloadError> {
    let sha256_from_path = append_to_path(from, ".sha256");
    let sha256_to_path = append_to_path(to, ".sha256");
    copy_file_create_dir(&sha256_from_path, &sha256_to_path)?;
    copy_file_create_dir(from, to)?;
    Ok(())
}

/// Copy a file, creating `to`'s directory if it doesn't exist.
pub fn copy_file_create_dir(from: &Path, to: &Path) -> Result<(), DownloadError> {
    if to.exists() {
        return Ok(());
    }
    if let Some(parent) = to.parent() {
        if !parent.exists() {
            fs::create_dir_all(parent)?;
        }
    }

    fs::copy(from, to)?;
    Ok(())
}

async fn one_download(
    client: &Client,
    url: &str,
    path: &Path,
    hash: Option<&str>,
    user_agent: &HeaderValue,
) -> Result<(), DownloadError> {
    let mut http_res = client
        .get(url)
        .header(USER_AGENT, user_agent)
        .send()
        .await?;
    let part_path = append_to_path(path, ".part");
    let mut sha256 = Sha256::new();
    {
        let mut f = create_file_create_dir(&part_path)?;
        let status = http_res.status();
        if status == 403 || status == 404 {
            let forbidden_path = append_to_path(path, ".notfound");
            let text = http_res.text().await?;
            fs::write(
                forbidden_path,
                format!("Server returned {}: {}", status, text),
            )?;
            return Err(DownloadError::NotFound {
                status: status.as_u16(),
                url: url.to_string(),
                data: text,
            });
        }

        while let Some(chunk) = http_res.chunk().await? {
            if hash.is_some() {
                sha256.update(&chunk);
            }
            f.write_all(&chunk)?;
        }
    }

    let f_hash = format!("{:x}", sha256.finalize());

    if let Some(h) = hash {
        if f_hash == h {
            move_if_exists(&part_path, path)?;
            Ok(())
        } else {
            let badsha_path = append_to_path(path, ".badsha256");
            fs::write(badsha_path, &f_hash)?;
            Err(DownloadError::MismatchedHash {
                expected: h.to_string(),
                actual: f_hash,
            })
        }
    } else {
        fs::rename(part_path, path)?;
        Ok(())
    }
}

/// Download file, verifying its hash, and retrying if needed
pub async fn download(
    client: &Client,
    url: &str,
    path: &Path,
    hash: Option<&str>,
    retries: usize,
    force_download: bool,
    user_agent: &HeaderValue,
) -> Result<(), DownloadError> {
    if path.exists() && !force_download {
        if let Some(h) = hash {
            // Verify SHA-256 hash on the filesystem.
            let mut file = tokio::fs::File::open(path).await?;
            let mut buf = [0u8; 4096];
            let mut sha256 = Sha256::new();

            loop {
                let n = file.read(&mut buf).await?;
                if n == 0 {
                    break;
                }

                sha256.update(&buf[..n]);
            }

            let f_hash = format!("{:x}", sha256.finalize());
            if h == f_hash {
                // Calculated hash matches specified hash.
                return Ok(());
            }
        } else {
            return Ok(());
        }
    }

    let mut res = Ok(());
    for _ in 0..=retries {
        // Keep the result of the *last* attempt: a retry that succeeds
        // must not report the error of an earlier failed attempt.
        res = one_download(client, url, path, hash, user_agent).await;
        if res.is_ok() {
            break;
        }
    }

    res
}

/// Fetch a `.sha256` sidecar file, failing with a typed error on any
/// non-2xx response. 403/404 map to `DownloadError::NotFound` (as for the
/// main artifact in `one_download`) so callers that skip missing artifacts
/// keep doing so; any other non-2xx maps to `DownloadError::HttpStatus`.
async fn download_sha256_file(
    client: &Client,
    url: &str,
    user_agent: &HeaderValue,
) -> Result<String, DownloadError> {
    let mut res = client
        .get(url)
        .header(USER_AGENT, user_agent)
        .send()
        .await?;
    let status = res.status();
    if status == 403 || status == 404 {
        let mut data = res.text().await.unwrap_or_default();
        if data.len() > MAX_ERROR_BODY_LEN {
            let mut end = MAX_ERROR_BODY_LEN;
            while !data.is_char_boundary(end) {
                end -= 1;
            }
            data.truncate(end);
        }
        warn!("sha256 file not found (status {status}): {url}");
        return Err(DownloadError::NotFound {
            status: status.as_u16(),
            url: url.to_string(),
            data,
        });
    }
    if !status.is_success() {
        return Err(DownloadError::HttpStatus {
            status: status.as_u16(),
            url: url.to_string(),
        });
    }
    if res
        .content_length()
        .is_some_and(|len| len > MAX_SHA256_FILE_LEN as u64)
    {
        return Err(DownloadError::InvalidSha256File {
            url: url.to_string(),
            reason: format!("body is larger than {MAX_SHA256_FILE_LEN} bytes"),
        });
    }
    let mut body = Vec::new();
    while let Some(chunk) = res.chunk().await? {
        if body.len() + chunk.len() > MAX_SHA256_FILE_LEN {
            return Err(DownloadError::InvalidSha256File {
                url: url.to_string(),
                reason: format!("body is larger than {MAX_SHA256_FILE_LEN} bytes"),
            });
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).map_err(|_| DownloadError::InvalidSha256File {
        url: url.to_string(),
        reason: "body is not valid UTF-8".to_string(),
    })
}

/// Extract the expected hash from the contents of a `.sha256` sidecar file
/// (`<64 hex chars>[<whitespace> <file name>]`). Never panics: short,
/// non-hex, or non-ASCII bodies are rejected with a typed error naming
/// `url`. The returned hash is lowercased to match `format!("{:x}")`.
fn parse_sha256_file(url: &str, data: &str) -> Result<String, DownloadError> {
    let invalid = |reason: &str| DownloadError::InvalidSha256File {
        url: url.to_string(),
        reason: reason.to_string(),
    };
    let bytes = data.as_bytes();
    let hash = bytes
        .get(..SHA256_HEX_LEN)
        .ok_or_else(|| invalid("body is shorter than 64 bytes"))?;
    if !hash.iter().all(u8::is_ascii_hexdigit) {
        return Err(invalid("first 64 bytes are not ASCII hex digits"));
    }
    if let Some(next) = bytes.get(SHA256_HEX_LEN) {
        if !next.is_ascii_whitespace() {
            return Err(invalid("hash is not followed by whitespace or end of file"));
        }
    }
    let hash = std::str::from_utf8(hash).expect("ASCII hex digits are valid UTF-8");
    Ok(hash.to_ascii_lowercase())
}

/// Download file and associated .sha256 file, verifying the hash, and retrying if needed
pub async fn download_with_sha256_file(
    client: &Client,
    url: &str,
    path: &Path,
    retries: usize,
    force_download: bool,
    user_agent: &HeaderValue,
) -> Result<(), DownloadError> {
    let sha256_url = format!("{url}.sha256");
    let sha256_data = download_sha256_file(client, &sha256_url, user_agent).await?;
    let sha256_hash = parse_sha256_file(&sha256_url, &sha256_data)?;

    download(
        client,
        url,
        path,
        Some(&sha256_hash),
        retries,
        force_download,
        user_agent,
    )
    .await?;

    let sha256_path = append_to_path(path, ".sha256");
    write_file_create_dir(&sha256_path, &sha256_data)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use tempfile::TempDir;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    /// Canned response: status line + body.
    type Route = (u16, Vec<u8>);

    /// Minimal HTTP/1.1 mock server: answers each request with the canned
    /// response for its path (404 if unknown) and closes the connection.
    async fn mock_server(routes: HashMap<String, Route>) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let routes = routes.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let req = String::from_utf8_lossy(&buf);
                    let path = req.split_whitespace().nth(1).unwrap_or("").to_string();
                    let (status, body) = routes
                        .get(&path)
                        .cloned()
                        .unwrap_or((404, b"not found".to_vec()));
                    let head = format!(
                        "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        addr
    }

    const ARTIFACT: &[u8] = b"artifact contents";

    fn artifact_sha256() -> String {
        format!("{:x}", Sha256::digest(ARTIFACT))
    }

    /// Run `download_with_sha256_file` for `/file` with the given sidecar
    /// response; the artifact itself is always served correctly.
    async fn run(sidecar: Route) -> (Result<(), DownloadError>, TempDir, PathBuf) {
        let mut routes = HashMap::new();
        routes.insert("/file".to_string(), (200, ARTIFACT.to_vec()));
        routes.insert("/file.sha256".to_string(), sidecar);
        let addr = mock_server(routes).await;
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("out/file");
        let ua = HeaderValue::from_static("crates-registry-test");
        // no_proxy: an HTTP(S)_PROXY in the environment must not intercept
        // requests to the local mock server.
        let client = Client::builder().no_proxy().build().unwrap();
        let res = download_with_sha256_file(
            &client,
            &format!("http://{addr}/file"),
            &path,
            0,
            false,
            &ua,
        )
        .await;
        (res, dir, path)
    }

    fn assert_no_sha256_written(path: &Path) {
        assert!(!append_to_path(path, ".sha256").exists());
    }

    #[tokio::test]
    async fn happy_path_downloads_and_writes_sidecar() {
        let sidecar = format!("{}  file\n", artifact_sha256());
        let (res, _dir, path) = run((200, sidecar.clone().into_bytes())).await;
        res.unwrap();
        assert_eq!(fs::read(&path).unwrap(), ARTIFACT);
        assert_eq!(
            fs::read_to_string(append_to_path(&path, ".sha256")).unwrap(),
            sidecar
        );
    }

    #[tokio::test]
    async fn happy_path_accepts_bare_uppercase_hash() {
        let sidecar = artifact_sha256().to_ascii_uppercase();
        let (res, _dir, path) = run((200, sidecar.into_bytes())).await;
        res.unwrap();
        assert_eq!(fs::read(&path).unwrap(), ARTIFACT);
    }

    #[tokio::test]
    async fn sidecar_404_is_not_found_error() {
        // A >= 64 byte error page used to be taken as the expected hash.
        let page = format!("<html>{}</html>", "x".repeat(100));
        let (res, _dir, path) = run((404, page.into_bytes())).await;
        match res {
            Err(DownloadError::NotFound { status, url, .. }) => {
                assert_eq!(status, 404);
                assert!(url.ends_with("/file.sha256"), "{url}");
            }
            other => panic!("expected NotFound, got {other:?}"),
        }
        assert!(!path.exists());
        assert_no_sha256_written(&path);
    }

    #[tokio::test]
    async fn sidecar_503_is_http_status_error() {
        let page = "y".repeat(200);
        let (res, _dir, path) = run((503, page.into_bytes())).await;
        match res {
            Err(DownloadError::HttpStatus { status, url }) => {
                assert_eq!(status, 503);
                assert!(url.ends_with("/file.sha256"), "{url}");
            }
            other => panic!("expected HttpStatus, got {other:?}"),
        }
        assert!(!path.exists());
        assert_no_sha256_written(&path);
    }

    #[tokio::test]
    async fn sidecar_short_body_is_invalid() {
        let (res, _dir, path) = run((200, b"0123456789".to_vec())).await;
        match res {
            Err(DownloadError::InvalidSha256File { url, .. }) => {
                assert!(url.ends_with("/file.sha256"), "{url}");
            }
            other => panic!("expected InvalidSha256File, got {other:?}"),
        }
        assert!(!path.exists());
        assert_no_sha256_written(&path);
    }

    #[tokio::test]
    async fn sidecar_non_ascii_body_is_invalid() {
        // 63 ASCII bytes then a multi-byte char straddling byte 64: the
        // old `&data[..64]` panicked here (not a char boundary).
        let body = format!("{}é  file\n", "a".repeat(63));
        let (res, _dir, path) = run((200, body.into_bytes())).await;
        assert!(
            matches!(res, Err(DownloadError::InvalidSha256File { .. })),
            "{res:?}"
        );
        assert!(!path.exists());
        assert_no_sha256_written(&path);
    }

    #[tokio::test]
    async fn sidecar_oversized_body_is_invalid() {
        let body = format!(
            "{}  {}\n",
            artifact_sha256(),
            "f".repeat(MAX_SHA256_FILE_LEN)
        );
        let (res, _dir, path) = run((200, body.into_bytes())).await;
        assert!(
            matches!(res, Err(DownloadError::InvalidSha256File { .. })),
            "{res:?}"
        );
        assert!(!path.exists());
        assert_no_sha256_written(&path);
    }

    #[test]
    fn parse_sha256_file_rejects_malformed() {
        let h = "a".repeat(64);
        assert_eq!(parse_sha256_file("u", &h).unwrap(), h);
        assert_eq!(parse_sha256_file("u", &format!("{h}\n")).unwrap(), h);
        assert!(parse_sha256_file("u", "").is_err());
        assert!(parse_sha256_file("u", &"g".repeat(64)).is_err());
        assert!(parse_sha256_file("u", &"a".repeat(65)).is_err());
        assert!(parse_sha256_file("u", &"é".repeat(40)).is_err());
    }
}
