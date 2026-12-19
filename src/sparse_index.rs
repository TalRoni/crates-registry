//! Serving the index over cargo's sparse protocol (`sparse+http://`).
//!
//! The sparse protocol is plain HTTP: cargo fetches `config.json` and one
//! file per crate it needs (e.g. `/index/se/rd/serde`), revalidating
//! cached copies with conditional requests. See
//! <https://doc.rust-lang.org/cargo/reference/registry-index.html#sparse-protocol>.
//!
//! Only `config.json` and crate index files are reachable: request paths
//! are matched against an explicit allow-list of the index layout before
//! any file system access, so `.git/` and anything outside the index
//! directory cannot be read (cf. issue #27).
//!
//! Files are served straight from the index working tree, so publishes
//! and yanks are visible as soon as their index file is replaced. (If a
//! publish/yank's git commit then fails and the file is restored, sparse
//! clients may briefly have seen the rolled-back change; they pick up the
//! restored file on their next revalidation.)

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use sha2::Digest as _;
use sha2::Sha256;
use tokio::io::AsyncReadExt as _;
use tracing::warn;
use warp::http::header;
use warp::http::HeaderMap;
use warp::http::HeaderValue;
use warp::http::Response;
use warp::http::StatusCode;
use warp::hyper::Body;
use warp::path::Tail;
use warp::Filter;
use warp::Rejection;

use crate::publish::crate_path;
use crate::publish::index_file_name;
use crate::publish::is_valid_crate_name;

/// The top-level index file describing the registry.
const CONFIG_FILE: &str = "config.json";

/// Index files may be cached, but must be revalidated (via `ETag` /
/// `Last-Modified`) on every use, so a publish or yank is visible to the
/// next request.
const CACHE_CONTROL: &str = "no-cache";

/// The outcome of validating a request path below `/index/`.
#[derive(Debug, PartialEq, Eq)]
enum IndexPath {
    /// A path that is allowed to be served, relative to the index root.
    File(PathBuf),
    /// A well-formed path that cannot name an index file.
    NotFound,
    /// A malformed or malicious path (traversal, encoded characters,
    /// hidden files such as `.git/`, ...).
    Invalid,
}

/// Map the raw (still percent-encoded) path below `/index/` to a file of
/// the index, using an explicit allow-list of the index layout.
fn resolve(tail: &str) -> IndexPath {
    // Index paths only consist of `[a-z0-9_-]`, `/` and the `.` of
    // `config.json`, so any percent-encoding is rejected outright rather
    // than decoded; this covers encoded traversal such as `%2e%2e%2f`
    // and encoded separators.
    if tail.is_empty() {
        return IndexPath::NotFound;
    }
    let suspicious = tail.contains('%')
        || tail.contains('\\')
        || tail.split('/').any(|segment| {
            segment.is_empty() || segment.starts_with('.') || segment.contains("..")
        });
    if suspicious {
        return IndexPath::Invalid;
    }

    if tail == CONFIG_FILE {
        return IndexPath::File(PathBuf::from(CONFIG_FILE));
    }

    // A crate file: `<layout prefix>/<name>`. Recompute the canonical
    // (lowercase, see #48) path for the name and require an exact match,
    // which rejects any other file, directory or casing.
    let name = match tail.rsplit_once('/') {
        Some((_, name)) => name,
        None => return IndexPath::NotFound,
    };
    if !is_valid_crate_name(name) {
        return IndexPath::NotFound;
    }
    let expected = crate_path(name).join(index_file_name(name));
    let expected = expected
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    if expected == tail {
        IndexPath::File(PathBuf::from(tail))
    } else {
        IndexPath::NotFound
    }
}

/// The strong `ETag` for an index file: a hash of its content.
fn etag(content: &[u8]) -> String {
    let hash = Sha256::digest(content);
    let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    format!("\"{hex}\"")
}

/// Whether an `If-None-Match` header value matches `etag` (weak
/// comparison, as required for `If-None-Match`).
fn if_none_match_matches(header_value: &str, etag: &str) -> bool {
    let strip_weak = |tag: &str| tag.trim().trim_start_matches("W/").to_string();
    let etag = strip_weak(etag);
    header_value
        .split(',')
        .map(str::trim)
        .any(|tag| tag == "*" || strip_weak(tag) == etag)
}

/// Whether the resource was not modified since the `If-Modified-Since`
/// header value. Unparsable dates and dates in the future are ignored
/// (treated as modified, RFC 9110, section 13.1.3).
///
/// HTTP dates have a one second resolution, so two updates within the
/// same second are indistinguishable here; clients that revalidate with
/// the `ETag` (as cargo does, and which takes precedence) are not
/// affected by this.
fn not_modified_since(header_value: &str, modified: SystemTime, now: SystemTime) -> bool {
    match httpdate::parse_http_date(header_value) {
        Ok(since) => since <= now && truncate_to_secs(modified) <= since,
        Err(_) => false,
    }
}

fn truncate_to_secs(time: SystemTime) -> SystemTime {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => UNIX_EPOCH + std::time::Duration::from_secs(duration.as_secs()),
        Err(_) => time,
    }
}

fn plain(status: StatusCode, body: &'static str) -> Response<Body> {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

/// Read a regular file and its modification time from a single handle.
async fn read_with_mtime(path: &Path) -> std::io::Result<(Vec<u8>, Option<SystemTime>)> {
    let mut file = tokio::fs::File::open(path).await?;
    let metadata = file.metadata().await?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "not a regular file",
        ));
    }
    let mut content = Vec::with_capacity(metadata.len() as usize);
    file.read_to_end(&mut content).await?;
    Ok((content, metadata.modified().ok()))
}

/// The value of a conditional request header, combining repeated
/// headers into one comma-separated list. Values that are not valid
/// UTF-8 are ignored, as invalid conditionals must be (RFC 9110,
/// section 13.1).
fn conditional_header(headers: &HeaderMap, name: header::HeaderName) -> Option<String> {
    let values = headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect::<Vec<_>>();
    (!values.is_empty()).then(|| values.join(","))
}

/// Serve a single request for `tail` below `/index/` from `root`.
async fn serve_index_file(
    root: &Path,
    tail: &str,
    if_none_match: Option<String>,
    if_modified_since: Option<String>,
) -> Response<Body> {
    let relative = match resolve(tail) {
        IndexPath::File(relative) => relative,
        IndexPath::NotFound => return plain(StatusCode::NOT_FOUND, "Not found\n"),
        IndexPath::Invalid => return plain(StatusCode::BAD_REQUEST, "Invalid index path\n"),
    };
    let path = root.join(relative);

    // Publishes and yanks replace index files atomically (write to a
    // temporary file, then rename), so a read sees either the old or the
    // new content, never a partial write.
    // Content and modification time are taken from the same open file,
    // so `Last-Modified` always describes the served version.
    let (content, modified) = match read_with_mtime(&path).await {
        Ok(result) => result,
        Err(err) => {
            // Missing file (unknown crate) or a directory in its place.
            if err.kind() != std::io::ErrorKind::NotFound {
                warn!("failed to read index file {}: {}", path.display(), err);
            }
            return plain(StatusCode::NOT_FOUND, "Not found\n");
        }
    };

    let etag = etag(&content);
    // `If-None-Match` takes precedence over `If-Modified-Since`
    // (RFC 9110, section 13.2.2).
    let not_modified = match (&if_none_match, &if_modified_since, modified) {
        (Some(inm), _, _) => if_none_match_matches(inm, &etag),
        (None, Some(ims), Some(modified)) => not_modified_since(ims, modified, SystemTime::now()),
        _ => false,
    };

    let mut response = if not_modified {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        response
    } else {
        let content_type = if tail == CONFIG_FILE {
            "application/json"
        } else {
            "text/plain; charset=utf-8"
        };
        let mut response = Response::new(Body::from(content));
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
        response
    };

    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&etag) {
        headers.insert(header::ETAG, value);
    }
    if let Some(modified) = modified {
        if let Ok(value) = HeaderValue::from_str(&httpdate::fmt_http_date(modified)) {
            headers.insert(header::LAST_MODIFIED, value);
        }
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(CACHE_CONTROL),
    );
    response
}

/// `GET`/`HEAD /index/<path>`: the sparse index rooted at `index_root`.
///
/// Every `GET`/`HEAD` request below `/index` is answered here (200, 304,
/// 400 or a plain 404), so such requests never fall through to other
/// routes.
pub(crate) fn sparse_index(
    index_root: PathBuf,
) -> impl Filter<Extract = (Response<Body>,), Error = Rejection> + Clone {
    let index_root = Arc::new(index_root);
    warp::path("index")
        .and(warp::get().or(warp::head()).unify())
        // Also matches `/index` and `/index/` (with an empty tail).
        .and(warp::path::tail())
        .and(warp::header::headers_cloned())
        .then(move |tail: Tail, headers: HeaderMap| {
            let index_root = index_root.clone();
            let if_none_match = conditional_header(&headers, header::IF_NONE_MATCH);
            let if_modified_since = conditional_header(&headers, header::IF_MODIFIED_SINCE);
            async move {
                serve_index_file(&index_root, tail.as_str(), if_none_match, if_modified_since).await
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::net::SocketAddr;
    use std::time::Duration;

    use tempfile::tempdir;
    use tempfile::TempDir;
    use warp::http::Method;

    use crate::index::Index;
    use crate::publish::write_file_atomically;

    const MY_LIB_LINE: &str = r#"{"name":"my-lib","vers":"0.1.0","deps":[],"cksum":"abc","features":{},"yanked":false,"links":null}"#;

    /// A registry root with a real index (git repository +
    /// `config.json`) containing one crate at `<root>/index`, plus a
    /// secret file next to the index that must never be reachable.
    struct TestIndex {
        _registry: TempDir,
        index: PathBuf,
    }

    impl TestIndex {
        fn path(&self) -> &Path {
            &self.index
        }
    }

    async fn index_with_crate() -> TestIndex {
        let registry = tempdir().unwrap();
        let index = registry.path().join("index");
        let addr: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let _index = Index::new(&index, &addr.into()).await.unwrap();
        std::fs::create_dir_all(index.join("my/-l")).unwrap();
        std::fs::write(index.join("my/-l/my-lib"), MY_LIB_LINE).unwrap();
        std::fs::write(registry.path().join("secret-token.txt"), "s3cret").unwrap();
        TestIndex {
            _registry: registry,
            index,
        }
    }

    async fn get(
        root: &Path,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
    ) -> Response<Body> {
        let mut request = warp::test::request().method(method.as_str()).path(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let filter = sparse_index(root.to_path_buf());
        request.filter(&filter).await.unwrap()
    }

    async fn body(response: Response<Body>) -> String {
        let bytes = warp::hyper::body::to_bytes(response.into_body())
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[test]
    fn resolve_allow_list() {
        let file = |p: &str| IndexPath::File(PathBuf::from(p));
        assert_eq!(resolve("config.json"), file("config.json"));
        assert_eq!(resolve("1/a"), file("1/a"));
        assert_eq!(resolve("2/ab"), file("2/ab"));
        assert_eq!(resolve("3/a/abc"), file("3/a/abc"));
        assert_eq!(resolve("se/rd/serde"), file("se/rd/serde"));
        assert_eq!(resolve("my/-l/my-lib"), file("my/-l/my-lib"));
        assert_eq!(resolve("my/-l/my_lib"), IndexPath::NotFound);

        // Well-formed but not an index file.
        assert_eq!(resolve(""), IndexPath::NotFound);
        assert_eq!(resolve("serde"), IndexPath::NotFound);
        assert_eq!(resolve("se/rd"), IndexPath::NotFound);
        assert_eq!(resolve("xx/yy/serde"), IndexPath::NotFound);
        assert_eq!(resolve("1/ab"), IndexPath::NotFound);
        // Index files are lowercase only (#48).
        assert_eq!(resolve("Se/rd/Serde"), IndexPath::NotFound);
        assert_eq!(resolve("se/rd/Serde"), IndexPath::NotFound);
        assert_eq!(resolve("info/refs"), IndexPath::NotFound);
        assert_eq!(resolve("HEAD"), IndexPath::NotFound);
        assert_eq!(resolve("config.json."), IndexPath::NotFound);

        // Traversal, encodings and hidden files.
        for invalid in [
            "..",
            "../token.txt",
            "se/../../token.txt",
            "se/rd/serde/..",
            ".git/config",
            ".git/HEAD",
            ".git",
            "%2e%2e/token.txt",
            "%2E%2E%2Ftoken.txt",
            "se%2frd%2fserde",
            "..%5ctoken.txt",
            "se\\rd\\serde",
            "se//rd/serde",
            "se/rd/serde/",
            "/etc/passwd",
        ] {
            assert_eq!(resolve(invalid), IndexPath::Invalid, "{invalid}");
        }
    }

    #[test]
    fn if_none_match_parsing() {
        let tag = "\"abc\"";
        assert!(if_none_match_matches("\"abc\"", tag));
        assert!(if_none_match_matches("W/\"abc\"", tag));
        assert!(if_none_match_matches("\"x\", \"abc\"", tag));
        assert!(if_none_match_matches("*", tag));
        assert!(!if_none_match_matches("\"abd\"", tag));
        assert!(!if_none_match_matches("abc", tag));
    }

    #[tokio::test]
    async fn config_json_is_served() {
        let root = index_with_crate().await;
        let response = get(root.path(), Method::GET, "/index/config.json", &[]).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        let config: serde_json::Value = serde_json::from_str(&body(response).await).unwrap();
        assert_eq!(
            config["dl"],
            "http://127.0.0.1:5000/api/v1/crates/{crate}/{version}/download"
        );
        assert_eq!(config["api"], "http://127.0.0.1:5000");
    }

    #[tokio::test]
    async fn crate_file_is_served_with_validators() {
        let root = index_with_crate().await;
        let response = get(root.path(), Method::GET, "/index/my/-l/my-lib", &[]).await;
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers().clone();
        assert_eq!(headers[header::ETAG], etag(MY_LIB_LINE.as_bytes()).as_str());
        assert!(headers.contains_key(header::LAST_MODIFIED));
        assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
        assert_eq!(body(response).await, MY_LIB_LINE);
    }

    #[tokio::test]
    async fn head_returns_headers() {
        let root = index_with_crate().await;
        let response = get(root.path(), Method::HEAD, "/index/my/-l/my-lib", &[]).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().contains_key(header::ETAG));
        assert!(response.headers().contains_key(header::LAST_MODIFIED));
    }

    #[tokio::test]
    async fn conditional_requests() {
        let root = index_with_crate().await;
        let first = get(root.path(), Method::GET, "/index/my/-l/my-lib", &[]).await;
        let etag = first.headers()[header::ETAG].to_str().unwrap().to_string();
        let last_modified = first.headers()[header::LAST_MODIFIED]
            .to_str()
            .unwrap()
            .to_string();

        let response = get(
            root.path(),
            Method::GET,
            "/index/my/-l/my-lib",
            &[("If-None-Match", &etag)],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(response.headers()[header::ETAG], etag.as_str());
        assert_eq!(body(response).await, "");

        let response = get(
            root.path(),
            Method::HEAD,
            "/index/my/-l/my-lib",
            &[("If-None-Match", &etag)],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);

        let response = get(
            root.path(),
            Method::GET,
            "/index/my/-l/my-lib",
            &[("If-Modified-Since", &last_modified)],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);

        // An older date or a different ETag gets the full content.
        let old = httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_secs(1_000_000));
        let response = get(
            root.path(),
            Method::GET,
            "/index/my/-l/my-lib",
            &[("If-Modified-Since", &old)],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);

        // `If-None-Match` takes precedence over `If-Modified-Since`.
        let response = get(
            root.path(),
            Method::GET,
            "/index/my/-l/my-lib",
            &[
                ("If-None-Match", "\"stale\""),
                ("If-Modified-Since", &last_modified),
            ],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body(response).await, MY_LIB_LINE);
    }

    /// An updated index file (e.g. after a publish or yank) is served
    /// immediately and revalidation with the old ETag yields the new
    /// content, even within the same second.
    #[tokio::test]
    async fn update_is_visible_immediately() {
        let root = index_with_crate().await;
        let first = get(root.path(), Method::GET, "/index/my/-l/my-lib", &[]).await;
        let old_etag = first.headers()[header::ETAG].to_str().unwrap().to_string();

        let yanked = MY_LIB_LINE.replace("\"yanked\":false", "\"yanked\":true");
        write_file_atomically(&root.path().join("my/-l/my-lib"), yanked.as_bytes()).unwrap();

        let response = get(
            root.path(),
            Method::GET,
            "/index/my/-l/my-lib",
            &[("If-None-Match", &old_etag)],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_ne!(response.headers()[header::ETAG], old_etag.as_str());
        assert_eq!(body(response).await, yanked);
    }

    #[tokio::test]
    async fn conditional_header_edge_cases() {
        let root = index_with_crate().await;
        let first = get(root.path(), Method::GET, "/index/my/-l/my-lib", &[]).await;
        let etag = first.headers()[header::ETAG].to_str().unwrap().to_string();

        // A date in the future is ignored.
        let future = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(86_400));
        let response = get(
            root.path(),
            Method::GET,
            "/index/my/-l/my-lib",
            &[("If-Modified-Since", &future)],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);

        // Repeated `If-None-Match` headers form one list.
        let response = get(
            root.path(),
            Method::GET,
            "/index/my/-l/my-lib",
            &[("If-None-Match", "\"other\""), ("If-None-Match", &etag)],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);

        // A non-UTF-8 conditional is ignored, not turned into a rejection.
        let filter = sparse_index(root.path().to_path_buf());
        let response = warp::test::request()
            .path("/index/my/-l/my-lib")
            .header(
                "If-None-Match",
                HeaderValue::from_bytes(b"\"\xff\"").unwrap(),
            )
            .filter(&filter)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn unknown_crate_is_plain_404() {
        let root = index_with_crate().await;
        for path in [
            "/index/se/rd/serde",
            "/index/se/rd",
            "/index/",
            "/index",
            "/index/HEAD",
            "/index/info/refs",
            "/index/my/-l/My-Lib",
        ] {
            let response = get(root.path(), Method::GET, path, &[]).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "text/plain; charset=utf-8"
            );
            assert_eq!(body(response).await, "Not found\n");
        }
    }

    #[tokio::test]
    async fn git_dir_and_traversal_are_rejected() {
        let root = index_with_crate().await;
        assert!(root.path().join(".git/config").is_file());
        for path in [
            "/index/.git/config",
            "/index/.git/HEAD",
            "/index/../secret-token.txt",
            "/index/my/../../secret-token.txt",
            "/index/%2e%2e/secret-token.txt",
            "/index/%2E%2E%2Fsecret-token.txt",
            "/index/..%2fsecret-token.txt",
            "/index/.%2e/secret-token.txt",
            "/index/my%2f-l%2fmy-lib",
            "/index/..%5csecret-token.txt",
        ] {
            let response = get(root.path(), Method::GET, path, &[]).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
            let body = body(response).await;
            assert!(!body.contains("s3cret"), "{path}");
            assert!(!body.contains("[core]"), "{path}");
        }
    }

    #[tokio::test]
    async fn other_methods_are_not_handled() {
        let root = index_with_crate().await;
        let filter = sparse_index(root.path().to_path_buf());
        let result = warp::test::request()
            .method("PUT")
            .path("/index/my/-l/my-lib")
            .filter(&filter)
            .await;
        assert!(result.is_err());
    }
}
