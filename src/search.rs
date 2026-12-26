//! `GET /api/v1/crates?q=&per_page=`: the endpoint behind `cargo search`
//! (issue #3).
//!
//! See <https://doc.rust-lang.org/cargo/reference/registry-web-api.html#search>.
//!
//! Crates are matched by name only, against the file names of the index
//! working tree, so there is no separate search index to maintain and
//! publishes and yanks are visible immediately. Only the index files of
//! the crates on the returned page are read. Descriptions are not part
//! of the index, so they are neither searched nor returned.

use std::cmp::Reverse;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::anyhow;
use anyhow::Context as _;
use anyhow::Result;
use semver::Version;
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::Semaphore;
use tracing::error;
use tracing::warn;
use warp::Filter;
use warp::Rejection;

use crate::publish::crate_path;
use crate::publish::index_file_name;
use crate::publish::is_valid_crate_name;
use crate::publish::normalized_crate_name;
use crate::serve::ServerError;

/// Number of results if the request has no `per_page`, as specified by
/// the cargo Web API.
const DEFAULT_PER_PAGE: usize = 10;

/// Upper bound for `per_page`, as specified by the cargo Web API. Larger
/// values are capped, not rejected.
const MAX_PER_PAGE: usize = 100;

/// Searches list the whole index and need no authentication, so only
/// this many run at a time; further ones wait.
const MAX_CONCURRENT_SEARCHES: usize = 4;

/// Upper bound for the length of the query in bytes. Every word is looked
/// for in every crate name, so an unbounded query could keep the server
/// busy for seconds. Crate names have at most 64 characters.
const MAX_QUERY_LEN: usize = 256;

/// Depth of crate files below the index root (`se/rd/serde`).
const MAX_INDEX_DEPTH: usize = 3;

#[derive(Debug, Deserialize)]
struct SearchQuery {
    #[serde(default)]
    q: String,
    per_page: Option<u64>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct SearchResults {
    crates: Vec<FoundCrate>,
    meta: Meta,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct FoundCrate {
    name: String,
    max_version: String,
    /// Always `null`: the index does not contain descriptions.
    description: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct Meta {
    /// Number of matching crates, including those beyond `per_page`.
    total: usize,
}

/// The fields of an index entry that a search result needs.
#[derive(Deserialize)]
struct EntrySummary {
    name: String,
    vers: String,
    #[serde(default)]
    yanked: bool,
}

/// Collect the names (lowercase, as in the index) of all crates in the
/// index directory `dir`, which is `depth` levels below `root`.
fn collect_crate_names(
    root: &Path,
    dir: &Path,
    depth: usize,
    names: &mut Vec<String>,
) -> Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        // A rolled back publish removes the directories it created.
        Err(err) if err.kind() == ErrorKind::NotFound && depth > 0 => return Ok(()),
        // One bad directory must not break the search for all others.
        Err(err) if depth > 0 => {
            warn!("failed to read directory {}: {}", dir.display(), err);
            return Ok(());
        }
        Err(err) => {
            return Err(err).with_context(|| format!("failed to read directory {}", dir.display()))
        }
    };
    for entry in entries {
        let entry = entry.with_context(|| format!("failed to read directory {}", dir.display()))?;
        // Every directory and crate file of the index layout has a name
        // made of these characters. This skips `.git`, `config.json` and
        // temporary files.
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str().filter(|name| is_valid_crate_name(name)) else {
            continue;
        };
        let path = entry.path();
        let file_type = match entry.file_type() {
            // Symlinks are followed, as when serving the index.
            Ok(file_type) if file_type.is_symlink() => {
                std::fs::metadata(&path).map(|metadata| metadata.file_type())
            }
            file_type => file_type,
        };
        let Ok(file_type) = file_type else {
            continue;
        };
        if file_type.is_dir() {
            if depth + 1 < MAX_INDEX_DEPTH {
                collect_crate_names(root, &path, depth + 1, names)?;
            }
        } else if file_type.is_file()
            // Only files where cargo looks them up.
            && path.strip_prefix(root) == Ok(&crate_path(name).join(index_file_name(name)))
        {
            names.push(name.to_string());
        }
    }
    Ok(())
}

/// Read the index file of the crate `name` and return its search result:
/// the highest version that is not yanked, or the highest one if all are.
/// `None` if there is no usable entry.
fn read_crate(root: &Path, name: &str) -> Option<FoundCrate> {
    let path: PathBuf = root.join(crate_path(name)).join(index_file_name(name));
    let contents = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(err) => {
            warn!("failed to read index file {}: {}", path.display(), err);
            return None;
        }
    };
    contents
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| {
            serde_json::from_str::<EntrySummary>(line)
                .map_err(|err| warn!("invalid entry in index file {}: {}", path.display(), err))
                .ok()
        })
        // Publishing does not enforce semver; other versions sort lowest.
        .max_by_key(|entry| (!entry.yanked, Version::parse(&entry.vers).ok()))
        .map(|entry| FoundCrate {
            name: entry.name,
            max_version: entry.vers,
            description: None,
        })
}

/// Find the crates in the index at `root` whose name contains every word
/// of `query`, ignoring case and the difference between `-` and `_`. An
/// empty query matches every crate.
///
/// An exact match comes first, then names starting with the query, then
/// all others, each in alphabetical order.
fn search(root: &Path, query: &str, per_page: usize) -> Result<SearchResults> {
    let query = normalized_crate_name(query);
    // `cargo search foo bar` sends `foo+bar` with an escaped `+`.
    let words = query
        .split(|c: char| c == '+' || c.is_whitespace())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    let first = words.first().copied().unwrap_or_default();

    let mut names = Vec::new();
    collect_crate_names(root, root, 0, &mut names)?;

    let mut matches = names
        .into_iter()
        .filter_map(|name| {
            let normalized = normalized_crate_name(&name);
            words.iter().all(|word| normalized.contains(word)).then(|| {
                let rank = (normalized == first, normalized.starts_with(first));
                (Reverse(rank), name)
            })
        })
        .collect::<Vec<_>>();
    matches.sort_unstable();

    Ok(SearchResults {
        meta: Meta {
            total: matches.len(),
        },
        crates: matches
            .iter()
            .take(per_page)
            .filter_map(|(_, name)| read_crate(root, name))
            .collect(),
    })
}

/// `GET /api/v1/crates?q=&per_page=` for the index at `index_root`.
///
/// Like all index reads, this needs no authentication.
pub(crate) fn search_route(
    index_root: PathBuf,
) -> impl Filter<Extract = (warp::reply::Json,), Error = Rejection> + Clone {
    let index_root = Arc::new(index_root);
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_SEARCHES));
    warp::path!("api" / "v1" / "crates")
        .and(warp::get())
        .and(warp::query::<SearchQuery>())
        .and_then(move |query: SearchQuery| {
            let index_root = index_root.clone();
            let permits = permits.clone();
            async move {
                let per_page = query.per_page.map_or(DEFAULT_PER_PAGE, |per_page| {
                    per_page.min(MAX_PER_PAGE as u64) as usize
                });
                if query.q.len() > MAX_QUERY_LEN {
                    return Err(warp::reject::custom(ServerError(anyhow!(
                        "search query is too long: at most {} bytes are allowed",
                        MAX_QUERY_LEN
                    ))));
                }
                let result = async {
                    let permit = permits.acquire_owned().await?;
                    tokio::task::spawn_blocking(move || {
                        // Held until the work is done, even if the client
                        // disconnects.
                        let _permit = permit;
                        search(&index_root, &query.q, per_page)
                    })
                    .await
                    .context("search task failed")?
                }
                .await;
                result
                    .map(|results| warp::reply::json(&results))
                    .map_err(|err: anyhow::Error| {
                        // Anyone may search, so don't expose server paths.
                        error!("crate search failed: {:#}", err);
                        warp::reject::custom(ServerError(anyhow!("failed to read the crate index")))
                    })
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;
    use serde_json::Value;
    use tempfile::tempdir;
    use tempfile::TempDir;

    /// Write the index file of `name` with the given `(version, yanked)`
    /// entries.
    fn add_crate(root: &Path, name: &str, versions: &[(&str, bool)]) {
        let dir = root.join(crate_path(name));
        std::fs::create_dir_all(&dir).unwrap();
        let lines = versions
            .iter()
            .map(|(vers, yanked)| {
                json!({
                    "name": name, "vers": vers, "deps": [], "cksum": "abc",
                    "features": {}, "yanked": yanked, "links": null,
                })
                .to_string()
            })
            .collect::<Vec<_>>();
        std::fs::write(dir.join(index_file_name(name)), lines.join("\n")).unwrap();
    }

    fn index_with(names: &[&str]) -> TempDir {
        let root = tempdir().unwrap();
        std::fs::write(root.path().join("config.json"), "{}").unwrap();
        for name in names {
            add_crate(root.path(), name, &[("0.1.0", false)]);
        }
        root
    }

    async fn get(root: &Path, query: &str) -> Value {
        let response = warp::test::request()
            .path(&format!("/api/v1/crates{query}"))
            .reply(&search_route(root.to_path_buf()))
            .await;
        assert_eq!(response.status(), 200, "{query}");
        serde_json::from_slice(response.body()).unwrap()
    }

    fn names(response: &Value) -> Vec<&str> {
        response["crates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|found| found["name"].as_str().unwrap())
            .collect()
    }

    fn max_version(root: &Path, name: &str) -> String {
        read_crate(root, name).unwrap().max_version
    }

    #[tokio::test]
    async fn response_has_the_cargo_shape() {
        let root = index_with(&["My-Lib", "other"]);
        assert_eq!(
            get(root.path(), "?q=my&per_page=10").await,
            json!({
                "crates": [
                    {"name": "My-Lib", "max_version": "0.1.0", "description": null}
                ],
                "meta": {"total": 1},
            })
        );
    }

    #[tokio::test]
    async fn per_page_defaults_to_10_and_is_capped_at_100() {
        let all = (0..120).map(|i| format!("lib-{i:03}")).collect::<Vec<_>>();
        let root = index_with(&all.iter().map(String::as_str).collect::<Vec<_>>());
        for (query, count) in [
            ("?q=lib", 10),
            ("?q=lib&per_page=0", 0),
            ("?q=lib&per_page=3", 3),
            ("?q=lib&per_page=100", 100),
            ("?q=lib&per_page=101", 100),
            ("?q=lib&per_page=18446744073709551615", 100),
        ] {
            let response = get(root.path(), query).await;
            assert_eq!(names(&response), all[..count], "{query}");
            assert_eq!(response["meta"]["total"], 120, "{query}");
        }
    }

    #[tokio::test]
    async fn no_match_and_empty_query() {
        let root = index_with(&["a", "bc", "def", "ghij"]);
        for query in ["?q=nope", "?q=..%2F", "?q=config", "?q=%C3%A9"] {
            assert_eq!(
                get(root.path(), query).await,
                json!({"crates": [], "meta": {"total": 0}}),
                "{query}"
            );
        }
        // An empty or missing query lists all crates, of any name length.
        for query in ["", "?q=", "?q=%2B", "?per_page=10"] {
            let response = get(root.path(), query).await;
            assert_eq!(names(&response), ["a", "bc", "def", "ghij"], "{query}");
            assert_eq!(response["meta"]["total"], 4, "{query}");
        }

        let empty = index_with(&[]);
        assert_eq!(
            get(empty.path(), "?q=").await,
            json!({"crates": [], "meta": {"total": 0}})
        );
    }

    #[tokio::test]
    async fn names_are_normalized_and_ranked() {
        let root = index_with(&["a-foo-bar", "foo_bar", "foo-bar-x", "Foo-Baz", "unrelated"]);
        for query in ["foo-bar", "FOO_bar"] {
            let response = get(root.path(), &format!("?q={query}")).await;
            assert_eq!(names(&response), ["foo_bar", "foo-bar-x", "a-foo-bar"]);
        }
        // Several words must all match, as sent by `cargo search baz foo`.
        for query in ["baz%2Bfoo", "baz+foo", "baz%20foo"] {
            let response = get(root.path(), &format!("?q={query}")).await;
            assert_eq!(names(&response), ["Foo-Baz"], "{query}");
        }
    }

    #[test]
    fn max_version_is_the_highest_not_yanked() {
        let root = tempdir().unwrap();
        let root = root.path();
        // Compared as semver, not as strings or in publish order.
        add_crate(root, "aaaa", &[("0.10.0", false), ("0.9.0", false)]);
        assert_eq!(max_version(root, "aaaa"), "0.10.0");
        add_crate(root, "aaaa", &[("1.0.0", false), ("1.0.0-rc.1", false)]);
        assert_eq!(max_version(root, "aaaa"), "1.0.0");
        add_crate(root, "aaaa", &[("1.0.0", false), ("2.0.0", true)]);
        assert_eq!(max_version(root, "aaaa"), "1.0.0");
        // Only if every version is yanked is a yanked one reported.
        add_crate(root, "aaaa", &[("2.0.0", true), ("1.0.0", true)]);
        assert_eq!(max_version(root, "aaaa"), "2.0.0");
        add_crate(root, "aaaa", &[("1.0.0", false), ("not-semver", false)]);
        assert_eq!(max_version(root, "aaaa"), "1.0.0");
    }

    #[tokio::test]
    async fn stray_and_broken_files_do_not_fail_the_search() {
        let root = index_with(&["good-lib"]);
        let path = root.path();
        std::fs::create_dir_all(path.join(".git/refs")).unwrap();
        std::fs::write(path.join(".git/refs/lib"), "x").unwrap();
        // Not where cargo looks these up.
        std::fs::write(path.join("stray-lib"), "x").unwrap();
        std::fs::write(path.join("go/od/other-lib"), "x").unwrap();
        std::fs::write(path.join("go/od/.tmp-lib"), "x").unwrap();
        let response = get(path, "?q=lib").await;
        assert_eq!(names(&response), ["good-lib"]);
        assert_eq!(response["meta"]["total"], 1);

        // One bad line does not hide the crate's other versions.
        let file = path.join("go/od/good-lib");
        let contents = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, format!("{contents}\nnot json\n")).unwrap();
        assert_eq!(names(&get(path, "?q=lib").await), ["good-lib"]);
    }

    #[tokio::test]
    async fn query_length_is_limited() {
        let root = index_with(&["a"]);
        let route = search_route(root.path().to_path_buf());
        for (len, ok) in [(MAX_QUERY_LEN, true), (MAX_QUERY_LEN + 1, false)] {
            let result = warp::test::request()
                .path(&format!("/api/v1/crates?q={}", "a".repeat(len)))
                .filter(&route)
                .await;
            assert_eq!(result.is_ok(), ok, "{len}");
        }
    }

    #[tokio::test]
    async fn missing_index_error_has_no_server_path() {
        let root = tempdir().unwrap();
        let err = warp::test::request()
            .path("/api/v1/crates?q=a")
            .filter(&search_route(root.path().join("gone")))
            .await
            .err()
            .unwrap();
        let ServerError(err) = err.find::<ServerError>().unwrap();
        assert_eq!(format!("{err:#}"), "failed to read the crate index");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unreadable_directory_is_skipped() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = index_with(&["good-lib", "zzzz-lib"]);
        let dir = root.path().join("zz");
        let set_mode = |mode| {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        set_mode(0o000);
        // Permissions don't apply to root.
        if std::fs::read_dir(&dir).is_err() {
            assert_eq!(names(&get(root.path(), "?q=lib").await), ["good-lib"]);
        }
        set_mode(0o755);
    }
}
