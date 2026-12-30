use std::sync::Arc;

use anyhow::{anyhow, Result};
use glob::glob;
use include_dir::{include_dir, Dir};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::pin;
use toml::Table;
use tracing::error;
use warp::path::Tail;
use warp::reply::Response;
use warp::Filter;

use crate::auth::with_auth;
use crate::index::Index;
use crate::pack::{unpack_with_index, UnpackOptions};
use crate::pack_upload::{discard, receive, UploadError};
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
    std::fs::read_dir(root.join("rustup").join("dist"))?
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

fn load_config(path: &Path) -> Result<Table> {
    let content = std::fs::read_to_string(path)?;
    Ok(content.parse::<Table>()?)
}

/// Extract available platforms by mirror history file.
fn extract_available_platforms_for_channel(
    config: &Table,
    version_name: &str,
) -> Option<Vec<String>> {
    Some(
        config
            .get("versions")?
            .as_table()?
            .values()
            .flat_map(|v| v.as_array().cloned().unwrap_or_default())
            .filter_map(|p| {
                let p = p.as_str()?;
                let prefix = format!("cargo-{}-", version_name);
                let start_index = p.find(&prefix)? + prefix.len();
                Some(p[start_index..].strip_suffix("tar.xz")?.to_owned())
            })
            .collect::<Vec<String>>(),
    )
}

fn available_versions(root: &Path) -> Result<Versions> {
    let versions = glob(root.join("*.toml").to_str().unwrap())?
        .map(|conf_path| -> Result<_> {
            let conf_path: PathBuf = conf_path?;
            let conf_file = load_config(&conf_path)?;
            let file_name = conf_path.file_name().unwrap().to_str().unwrap();
            let is_nightly = file_name.contains("nightly");
            let version_name = if is_nightly {
                "nightly"
            } else {
                file_name
                    .strip_prefix("mirror-")
                    .ok_or(anyhow!("strip_prefix NoneError"))?
                    .strip_suffix("-history.toml")
                    .ok_or(anyhow!("strip_suffix NoneError"))?
            };
            let platforms: Vec<String> =
                extract_available_platforms_for_channel(&conf_file, version_name)
                    .ok_or(anyhow!("None Error channel config"))?;
            let version_name = if is_nightly {
                let date = file_name
                    .strip_prefix("mirror-nightly-")
                    .ok_or(anyhow!("strip_prefix NoneError"))?
                    .strip_suffix("-history.toml")
                    .ok_or(anyhow!("strip_suffix NoneError"))?;
                format!("{}-{}", version_name, date)
            } else {
                version_name.to_owned()
            };

            Ok((version_name, platforms))
        })
        .collect::<Result<HashMap<String, Vec<String>>>>()?;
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
                .map(|f| Response::new(f.contents().into()))
        });

    let api = frontend_api(root, token, index, unpack_options.into());
    home_page.or(api).or(static_files)
}
