use std::sync::Arc;

use anyhow::{anyhow, Result};
use include_dir::{include_dir, Dir, File};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::io::ErrorKind;
use std::path::Path;
use std::pin::pin;
use tracing::{error, warn};
use warp::http::{header, HeaderValue};
use warp::path::Tail;
use warp::reply::Response;
use warp::Filter;

use crate::auth::with_auth;
use crate::index::Index;
use crate::pack::{unpack_with_index, UnpackOptions};
use crate::pack_upload::{discard, receive, UploadError};
use crate::rustup::{get_channel_history, ChannelHistoryFile};
use crate::serve::ServerError;

static FRONTEND: Dir<'_> = include_dir!("$OUT_DIR/frontend_dist_folder/");

/// Upper bound on the size of an uploaded pack tar accepted by
/// `PUT /api/load-pack-file`. It bounds the disk space a single upload
/// takes. Chosen generously since pack files bundle whole Rust toolchain
/// installations.
const MAX_PACK_FILE_BYTES: u64 = 1024 * 1024 * 1024; // 1 GiB

/// More than [`MAX_PACK_FILE_BYTES`] were received, whatever the
/// `Content-Length` said.
#[derive(Debug)]
pub(crate) struct UploadTooLarge;

impl warp::reject::Reject for UploadTooLarge {}

/// The body of an upload ended early, usually as the client disconnected.
#[derive(Debug)]
struct UploadReadError(#[allow(dead_code)] warp::Error);

impl warp::reject::Reject for UploadReadError {}

fn available_platforms(root: &Path) -> Result<Vec<String>> {
    let entries = match std::fs::read_dir(root.join("rustup").join("dist")) {
        Ok(entries) => entries,
        // Nothing has been unpacked yet.
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    entries
        .map(|entry| {
            let platform_folder = entry?;
            Ok(platform_folder.file_name().to_str().unwrap().to_owned())
        })
        .collect::<Result<Vec<_>>>()
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
struct Versions {
    // Channel name -> Platforms
    versions: HashMap<String, Vec<String>>,
}

/// The platform in the path of a `cargo` archive, or `None` for other files.
///
/// The version in the file name often differs from the channel name: `stable`
/// and `1.72` contain e.g. `cargo-1.72.1-<platform>.tar.xz`, and Rust 1.39.0
/// came with `cargo-0.40.0-<platform>.tar.xz`.
fn cargo_archive_platform(path: &str) -> Option<&str> {
    let file_name = path.rsplit('/').next()?;
    let (version, platform) = file_name
        .strip_prefix("cargo-")?
        .strip_suffix(".tar.xz")?
        .split_once('-')?;
    let is_version = matches!(version, "nightly" | "beta" | "stable")
        || version.starts_with(|c: char| c.is_ascii_digit());
    is_version.then_some(platform)
}

/// The platforms a channel's history file has `cargo` for, over all its dates.
fn platforms_in_history(history: &ChannelHistoryFile) -> Vec<String> {
    let platforms: BTreeSet<&str> = history
        .versions
        .values()
        .flatten()
        .filter_map(|path| cargo_archive_platform(path))
        .collect();
    platforms.into_iter().map(str::to_owned).collect()
}

/// The channels with a `mirror-<channel>-history.toml` in `root`. A history
/// file that can't be read is skipped, so it doesn't hide the others.
fn available_versions(root: &Path) -> Result<Versions> {
    let mut versions = HashMap::new();
    for entry in std::fs::read_dir(root)? {
        let file_name = entry?.file_name();
        let Some(channel) = file_name
            .to_str()
            .and_then(|name| name.strip_prefix("mirror-")?.strip_suffix("-history.toml"))
        else {
            continue;
        };
        match get_channel_history(root, channel) {
            Ok(history) => {
                versions.insert(channel.to_owned(), platforms_in_history(&history));
            }
            Err(err) => warn!("skipping {}: {err}", file_name.to_string_lossy()),
        }
    }
    Ok(Versions { versions })
}

fn frontend_api(
    root: &Path,
    token: Arc<String>,
    index: Arc<Index>,
    unpack_options: UnpackOptions,
) -> impl warp::Filter<Extract = (impl warp::Reply,), Error = warp::Rejection> + Clone {
    let path_for_platforms = root.to_path_buf();
    let available_platforms = warp::path("api")
        .and(warp::path("available-platforms"))
        .and(warp::get())
        .and_then(move || {
            let path_for_api = path_for_platforms.clone();
            async move {
                available_platforms(&path_for_api)
                    .map_err(|e| warp::reject::custom(ServerError(e)))
                    .map(|platforms| warp::reply::json(&platforms))
            }
        });

    let path_for_versions = root.to_path_buf();
    let versions_for_channel = warp::path("api")
        .and(warp::path("versions"))
        .and(warp::get())
        .and_then(move || {
            let path_for_version = path_for_versions.clone();
            async move {
                available_versions(&path_for_version)
                    .map_err(|e| warp::reject::custom(ServerError(e)))
                    .map(|versions| warp::reply::json(&versions))
            }
        });
    let path_for_loading = root.to_path_buf();
    // `/api/load-pack-file` unpacks an uploaded tar archive directly into
    // the registry root, so it's gated behind the same shared bearer
    // token as `/api/v1/crates/new`, and the body is capped at
    // `MAX_PACK_FILE_BYTES` (see issue #29), by its `Content-Length` and
    // again while it is streamed to a temp file in the root (#123). The
    // actual unpack runs via `tokio::task::spawn_blocking` (src/pack.rs)
    // so it doesn't block the async executor. Crates carried by the pack
    // (#63) are merged into the server's index under its publish lock.
    // `unpack_options` caps what the pack may expand to (#82) and says
    // whether it needs a manifest (#107).
    let load_pack_file = warp::path("api")
        .and(warp::path("load-pack-file"))
        .and(warp::put())
        .and(with_auth(token))
        .and(warp::body::content_length_limit(MAX_PACK_FILE_BYTES))
        .and(warp::body::stream())
        .and(warp::header::optional::<String>("Content-Type"))
        .and_then(move |body, content_type: Option<String>| {
            let path_for_loading = path_for_loading.clone();
            let index = index.clone();
            async move {
                let mut body = pin!(body);
                if !matches!(content_type, Some(file_type) if file_type == "application/x-tar") {
                    error!("Invalid content type. support only tar files (application/x-tar)");
                    discard(&mut body, MAX_PACK_FILE_BYTES).await;
                    return Err(warp::reject::custom(ServerError(anyhow!(
                        "Invalid content type. support only tar files (application/x-tar)"
                    ))));
                }

                let upload = receive(&mut body, &path_for_loading, MAX_PACK_FILE_BYTES)
                    .await
                    .map_err(|err| match err {
                        UploadError::Create(err) => warp::reject::custom(ServerError(anyhow!(err))),
                        UploadError::Write(err) => {
                            error!("error writing file: {}", err);
                            warp::reject::reject()
                        }
                        UploadError::Read(err) => warp::reject::custom(UploadReadError(err)),
                        UploadError::TooLarge(_) => warp::reject::custom(UploadTooLarge),
                    })?;
                // The unpack goes on if the client disconnects, so its task
                // owns the file and removes it when done.
                crate::critical::spawn(async move {
                    unpack_with_index(
                        upload.path(),
                        &path_for_loading,
                        Some(index),
                        unpack_options,
                    )
                    .await
                })
                .await
                .map_err(|e| warp::reject::custom(ServerError(anyhow!(e))))?
                .map_err(|e| warp::reject::custom(ServerError(e)))?;
                Ok(warp::reply())
            }
        });

    available_platforms
        .or(versions_for_channel)
        .or(load_pack_file)
}

/// A response with `file` and the `Content-Type` for its extension.
fn static_file_response(file: &'static File<'static>) -> Response {
    let mime = mime_guess::from_path(file.path()).first_or_octet_stream();
    let mut response = Response::new(file.contents().into());
    if let Ok(content_type) = HeaderValue::from_str(mime.as_ref()) {
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, content_type);
    }
    response
}

pub fn serve_frontend(
    root: &Path,
    token: Arc<String>,
    index: Arc<Index>,
    unpack_options: impl Into<UnpackOptions>,
) -> impl warp::Filter<Extract = (impl warp::Reply,), Error = warp::Rejection> + Clone {
    let home_page = warp::path::end().and(warp::get()).and_then(|| async {
        FRONTEND
            .get_file("index.html")
            .ok_or_else(warp::reject::not_found)
            .map(|f| warp::reply::html(f.contents()))
    });

    let static_files = warp::get()
        .and(warp::path::tail())
        .and_then(|path: Tail| async move {
            FRONTEND
                .get_file(path.as_str())
                .ok_or_else(warp::reject::not_found)
                .map(static_file_response)
        });

    let api = frontend_api(root, token, index, unpack_options.into());
    home_page.or(api).or(static_files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::UnpackLimits;
    use std::fs;
    use std::net::SocketAddr;
    use warp::http::StatusCode;

    const LINUX: &str = "x86_64-unknown-linux-gnu";
    const WINDOWS: &str = "x86_64-pc-windows-msvc";

    /// Write `mirror-<channel>-history.toml` with a list of files per date.
    fn write_history(root: &Path, channel: &str, dates: &[(&str, &[String])]) {
        let mut content = String::from("[versions]\n");
        for (date, files) in dates {
            content.push_str(&format!("{date} = {files:?}\n"));
        }
        fs::write(root.join(format!("mirror-{channel}-history.toml")), content).unwrap();
    }

    fn cargo(date: &str, version: &str, platform: &str) -> String {
        format!("dist/{date}/cargo-{version}-{platform}.tar.xz")
    }

    /// Send `GET <path>` to the frontend routes of a registry in `root`.
    async fn get(root: &Path, path: &str) -> warp::http::Response<bytes::Bytes> {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let index = Index::new(root.join("index"), &addr.into()).await.unwrap();
        let routes = serve_frontend(
            root,
            Arc::new("token".to_owned()),
            Arc::new(index),
            UnpackLimits::default(),
        );
        warp::test::request().path(path).reply(&routes).await
    }

    async fn get_json(root: &Path, path: &str) -> serde_json::Value {
        let response = get(root, path).await;
        assert_eq!(response.status(), StatusCode::OK, "{response:?}");
        serde_json::from_slice(response.body()).unwrap()
    }

    #[test]
    fn platform_is_read_from_cargo_archive_names() {
        for (path, platform) in [
            (cargo("2026-12-24", "1.101.0", LINUX), Some(LINUX)),
            (cargo("2027-01-02", "nightly", WINDOWS), Some(WINDOWS)),
            (cargo("2026-12-27", "beta", LINUX), Some(LINUX)),
            (format!("cargo-1.72.1-{LINUX}.tar.xz"), Some(LINUX)),
            (format!("dist/d/clippy-1.72.1-{LINUX}.tar.xz"), None),
            (format!("dist/d/cargo-fmt-{LINUX}.tar.xz"), None),
            (format!("dist/d/cargo-1.72.1-{LINUX}.tar.gz"), None),
            ("dist/d/cargo-1.72.1.tar.xz".to_owned(), None),
            (format!("dist/cargo-1.72.1-{LINUX}.tar.xz/x"), None),
        ] {
            assert_eq!(cargo_archive_platform(&path), platform, "{path}");
        }
    }

    #[tokio::test]
    async fn versions_lists_every_channel_with_its_platforms() {
        let root = tempfile::tempdir().unwrap();
        // The channel name, and the version its cargo files are named after.
        for (channel, version) in [
            ("stable", "1.101.0"),
            ("beta", "beta"),
            ("nightly", "nightly"),
            ("nightly-2023-03-04", "nightly"),
            ("1.72", "1.72.1"),
            ("1.72.1", "1.72.1"),
            ("1.39.0", "0.40.0"),
        ] {
            let files = [
                cargo("2023-03-04", version, LINUX),
                format!("dist/2023-03-04/rustc-{version}-aarch64-apple-darwin.tar.xz"),
                cargo("2023-03-04", version, WINDOWS),
            ];
            write_history(root.path(), channel, &[("2023-03-04", &files)]);
        }

        let platforms = [WINDOWS, LINUX];
        assert_eq!(
            get_json(root.path(), "/api/versions").await,
            serde_json::json!({ "versions": {
                "stable": platforms,
                "beta": platforms,
                "nightly": platforms,
                "nightly-2023-03-04": platforms,
                "1.72": platforms,
                "1.72.1": platforms,
                "1.39.0": platforms,
            }})
        );
    }

    #[test]
    fn platforms_of_several_dates_are_merged() {
        let root = tempfile::tempdir().unwrap();
        write_history(
            root.path(),
            "stable",
            &[
                ("2026-11-12", &[cargo("2026-11-12", "1.100.0", LINUX)]),
                (
                    "2026-12-24",
                    &[
                        cargo("2026-12-24", "1.101.0", LINUX),
                        cargo("2026-12-24", "1.101.0", WINDOWS),
                    ],
                ),
            ],
        );
        let versions = available_versions(root.path()).unwrap().versions;
        assert_eq!(versions["stable"], [WINDOWS, LINUX]);
    }

    #[tokio::test]
    async fn versions_skips_bad_and_unrelated_files() {
        let root = tempfile::tempdir().unwrap();
        let files = [cargo("2023-09-19", "1.72.1", LINUX)];
        write_history(root.path(), "1.72.1", &[("2023-09-19", &files)]);
        for (name, content) in [
            ("mirror-1.70.0-history.toml", "not toml ["),
            ("mirror-1.71.0-history.toml", "other = 1"),
            ("config.toml", "[versions]"),
            ("mirror-1.73.0-history.toml.part", "[versions]"),
        ] {
            fs::write(root.path().join(name), content).unwrap();
        }
        fs::create_dir(root.path().join("mirror-1.74.0-history.toml")).unwrap();

        assert_eq!(
            get_json(root.path(), "/api/versions").await,
            serde_json::json!({ "versions": { "1.72.1": [LINUX] } })
        );
    }

    #[tokio::test]
    async fn available_platforms_lists_rustup_dist() {
        let root = tempfile::tempdir().unwrap();
        let path = "/api/available-platforms";
        assert_eq!(get_json(root.path(), path).await, serde_json::json!([]));

        fs::create_dir_all(root.path().join("rustup/dist").join(LINUX)).unwrap();
        assert_eq!(
            get_json(root.path(), path).await,
            serde_json::json!([LINUX])
        );
    }

    #[tokio::test]
    async fn static_files_have_a_content_type() {
        static FILES: [(File<'static>, &str); 5] = [
            (File::new("static/js/main.1a2b.js", b""), "text/javascript"),
            (File::new("static/css/main.1a2b.css", b""), "text/css"),
            (File::new("static/media/logo.svg", b""), "image/svg+xml"),
            (File::new("manifest.json", b""), "application/json"),
            (File::new("LICENSE", b""), "application/octet-stream"),
        ];
        for (file, content_type) in &FILES {
            let response = static_file_response(file);
            assert_eq!(response.headers()[header::CONTENT_TYPE], content_type);
        }

        // The only file that is also in CI's placeholder frontend build.
        let root = tempfile::tempdir().unwrap();
        let response = get(root.path(), "/index.html").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "text/html");
    }
}
