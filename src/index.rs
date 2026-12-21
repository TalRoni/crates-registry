use anyhow::ensure;
use anyhow::Context as _;
use anyhow::Result;
use futures::Stream;
use futures::StreamExt;
use itertools::process_results;
use itertools::Itertools;
use serde_json::from_str;
use serde_json::to_string;
use smolset::SmolSet;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fs::create_dir_all;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::ops::Deref;
use std::ops::DerefMut;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::process::Command;
use tokio_util::io::ReaderStream;
use tracing::warn;

use git2::{Config as GitConfig, Repository, Signature};

use crate::public_url::PublicUrl;

use serde::Deserialize;
use serde::Serialize;
use serde_json::from_reader;
use serde_json::to_writer_pretty;
use tokio::sync::Mutex;
use tokio::sync::MutexGuard;
use warp::http;
use warp::path::Tail;
use warp::Reply as _;

#[derive(Debug, Deserialize, Serialize, Hash, PartialEq, Eq)]
pub struct Dep {
    /// Name of the dependency. If the dependency is renamed from the
    /// original package name, this is the new name. The original package
    /// name is stored in the `package` field.
    pub name: String,
    /// The semver requirement for this dependency.
    /// This must be a valid version requirement defined at
    /// https://github.com/steveklabnik/semver#requirements.
    pub req: String,
    /// Array of features (as strings) enabled for this dependency.
    pub features: Vec<String>,
    /// Boolean of whether or not this is an optional dependency.
    pub optional: bool,
    /// Boolean of whether or not default features are enabled.
    pub default_features: bool,
    /// The target platform for the dependency. null if not a target
    /// dependency. Otherwise, a string such as "cfg(windows)".
    pub target: Option<String>,
    /// The dependency kind.
    /// Note: this is a required field, but a small number of entries
    /// exist in the crates.io index with either a missing or null `kind`
    /// field due to implementation bugs.
    pub kind: Option<String>,
    /// The URL of the index of the registry where this dependency is from
    /// as a string. If not specified or null, it is assumed the
    /// dependency is in the current registry.
    pub registry: Option<String>,
    /// If the dependency is renamed, this is a string of the actual
    /// package name. If not specified or null, this dependency is not
    /// renamed.
    pub package: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, Hash, PartialEq, Eq)]
pub struct Entry {
    /// The name of the package.
    /// This must only contain alphanumeric, '-', or '_' characters.
    pub name: String,
    /// The version of the package this row is describing. This must be a
    /// valid version number according to the Semantic Versioning 2.0.0
    /// spec at https://semver.org/.
    pub vers: String,
    /// Array of direct dependencies of the package.
    pub deps: Vec<Dep>,
    /// A SHA-256 checksum of the '.crate' file.
    pub cksum: String,
    /// Set of features defined for the package. Each feature maps to an
    /// array of features or dependencies it enables.
    pub features: BTreeMap<String, Vec<String>>,
    /// Boolean of whether or not this version has been yanked.
    pub yanked: bool,
    /// The `links` string value from the package's manifest, or null if
    /// not specified. This field is optional and defaults to null.
    pub links: Option<String>,
    /// Set of features using the newer `dep:` (namespaced) or `pkg?/feat`
    /// (weak dependency) syntax. These are stored separately from
    /// `features` so that older versions of cargo, which cannot parse
    /// them, ignore them instead of failing. Absent if empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub features2: Option<BTreeMap<String, Vec<String>>>,
    /// The schema version of this entry. Absent is treated as 1; it is
    /// set to 2 when `features2` is present so that cargo versions that
    /// do not understand `features2` skip the entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v: Option<u32>,
    /// The minimal supported Rust version (the `rust-version` field of
    /// the package's manifest), used for MSRV-aware dependency
    /// resolution. Absent if not specified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rust_version: Option<String>,
}

impl Entry {
    /// Index schema version used when `features2` is present.
    pub const FEATURES2_SCHEMA_VERSION: u32 = 2;

    /// Whether a feature's values use syntax that older cargo versions
    /// cannot parse in the `features` field: namespaced dependencies
    /// (`dep:foo`) or weak dependency features (`foo?/bar`).
    pub fn is_features2_feature(values: &[String]) -> bool {
        values
            .iter()
            .any(|value| value.starts_with("dep:") || value.contains("?/"))
    }

    /// Split a full feature map (as sent in publish metadata) into the
    /// index's `features` and `features2` maps, following the cargo
    /// registry index format. `features2` is `None` if no feature needs
    /// the newer syntax.
    pub fn split_features(features: FeatureMap) -> (FeatureMap, Option<FeatureMap>) {
        let (features2, features): (BTreeMap<_, _>, BTreeMap<_, _>) = features
            .into_iter()
            .partition(|(_, values)| Self::is_features2_feature(values));
        let features2 = (!features2.is_empty()).then_some(features2);
        (features, features2)
    }
}

/// A feature map: feature name to the features/dependencies it enables.
pub type FeatureMap = BTreeMap<String, Vec<String>>;

pub(crate) struct Entries(SmolSet<[Entry; 10]>);

impl Deref for Entries {
    type Target = SmolSet<[Entry; 10]>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Entries {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl TryFrom<String> for Entries {
    type Error = serde_json::Error;

    fn try_from(value: String) -> std::result::Result<Self, Self::Error> {
        Ok(Self(
            value
                .lines()
                .map(from_str::<Entry>)
                .collect::<Result<SmolSet<[Entry; 10]>, Self::Error>>()?,
        ))
    }
}

impl TryInto<String> for Entries {
    type Error = serde_json::Error;

    fn try_into(self) -> std::result::Result<String, Self::Error> {
        process_results(
            self.0.into_iter().map(|entry| to_string(&entry)),
            |mut ser_entries| ser_entries.join("\n"),
        )
    }
}

/// An object representing a config.json file inside the index.
#[derive(Debug, Default, Deserialize, Serialize)]
struct Config {
    dl: String,
    api: Option<String>,
}

/// A struct representing a crate index.
pub struct Index {
    /// The root directory of the index.
    root: PathBuf,
    /// The git repository inside the index.
    repository: Mutex<Repository>,
    /// Lock serializing crate publishes against this index.
    ///
    /// Publishing is a read-modify-write of a crate's index file followed
    /// by writing the `.crate` file and a git commit. The `repository`
    /// mutex above only covers the commit itself, so without this lock
    /// two concurrent publishes of the same crate could both read the old
    /// index file and the later write would drop the other's version (and
    /// the duplicate-version check would be racy). See issue #43.
    publish_lock: Mutex<()>,
}

impl Index {
    // Create new index if there is already an index in the root the method just open it
    pub async fn new<P>(root: P, public_url: &PublicUrl) -> Result<Self>
    where
        P: Into<PathBuf>,
    {
        let mut index = Self::open_repository(root.into())?;
        index.ensure_has_commit().await?;
        index.ensure_config(public_url).await?;
        index.update_server_info()?;

        Ok(index)
    }

    /// Open (or create) the index at `root` without touching its
    /// `config.json`, for writers that don't know the public URL, such as
    /// the `unpack` CLI adding packed crates (#63). `serve` writes
    /// `config.json` on its next start.
    pub(crate) async fn open_without_config<P>(root: P) -> Result<Self>
    where
        P: Into<PathBuf>,
    {
        let mut index = Self::open_repository(root.into())?;
        index.ensure_has_commit().await?;
        Ok(index)
    }

    fn open_repository(root: PathBuf) -> Result<Self> {
        {
            let mut config = GitConfig::open_default()?;
            if let Err(err) = config.set_str("safe.directory", &format!("{}", root.display())) {
                warn!(
                    "Can't update the safe.directory in the gitconfig: error: {}",
                    err
                );
            }
        }

        let repository = match Repository::open(&root) {
            Ok(r) => r,
            Err(e) => {
                warn!(
                    "Can't open the git repository at {} try to init [{:?}]",
                    root.display(),
                    e
                );
                create_dir_all(&root)
                    .with_context(|| format!("failed to create directory {}", root.display()))?;
                Repository::init(&root).with_context(|| {
                    format!("failed to initialize git repository {}", root.display())
                })?
            }
        };

        Ok(Index {
            root,
            repository: Mutex::new(repository),
            publish_lock: Mutex::new(()),
        })
    }

    /// Acquire the lock serializing publishes to this index (see
    /// `publish_lock`). Hold the returned guard for the whole
    /// read-check-write-commit sequence of a publish.
    pub(crate) async fn lock_publish(&self) -> MutexGuard<'_, ()> {
        self.publish_lock.lock().await
    }

    /// Paths (relative to the root) of tracked files that are missing
    /// from the working tree, whether or not their removal is staged.
    pub(crate) async fn deleted_files(&self) -> Result<Vec<PathBuf>> {
        let repository = self.repository.lock().await;
        let mut options = git2::StatusOptions::new();
        options.include_untracked(false).include_ignored(false);
        let statuses = repository
            .statuses(Some(&mut options))
            .context("failed to retrieve git repository status")?;
        Ok(statuses
            .iter()
            .filter(|s| {
                s.status()
                    .intersects(git2::Status::WT_DELETED | git2::Status::INDEX_DELETED)
            })
            .filter_map(|s| s.path().ok().map(PathBuf::from))
            .collect())
    }

    /// Stage `files` and create a commit with them.
    ///
    /// Files that no longer exist in the working tree are staged as
    /// removals.
    ///
    /// If this fails before the commit is created, any staging done for
    /// `files` is discarded again (best effort), so that a later commit
    /// does not pick up changes from a failed one. Once the commit has
    /// been created this always returns `Ok`.
    pub async fn add_and_commit(
        &self,
        files: impl IntoIterator<Item = impl AsRef<Path>>,
        message: &str,
    ) -> Result<()> {
        let repository = self.repository.lock().await;

        let mut relative_paths = Vec::new();
        for file in files {
            let file: &Path = file.as_ref();
            let relative_path = if !file.is_relative() {
                file.strip_prefix(&self.root).with_context(|| {
                    format!(
                        "failed to make {} relative to {}",
                        file.display(),
                        self.root.display()
                    )
                })?
            } else {
                file
            };
            relative_paths.push(relative_path.to_path_buf());
        }

        if let Err(err) = Self::stage_and_commit(&repository, &relative_paths, message) {
            Self::discard_staged(&repository, &relative_paths);
            return Err(err);
        }

        // The commit exists at this point, so the change is durable and
        // must not be reported (or rolled back) as a failure. The info
        // for "dumb" HTTP serving is refreshed again on the next commit
        // and on startup.
        if let Err(err) = self.update_server_info() {
            warn!("failed to update git server info after commit: {:#}", err);
        }
        Ok(())
    }

    fn stage_and_commit(
        repository: &Repository,
        relative_paths: &[PathBuf],
        message: &str,
    ) -> Result<()> {
        let refname = "HEAD";
        let signature = Signature::now("CrateRegistry", "crates@registry")?;

        let mut index = repository
            .index()
            .context("failed to retrieve git repository index")?;
        let workdir = repository.workdir();
        for relative_path in relative_paths {
            // A path that no longer exists in the working tree is staged
            // as a removal (e.g. an index file that was moved to its
            // lowercase location, see issue #48).
            let removed = workdir.is_some_and(|dir| {
                matches!(
                    dir.join(relative_path).symlink_metadata(),
                    Err(err) if err.kind() == ErrorKind::NotFound
                )
            });
            if removed {
                index
                    .remove_path(relative_path)
                    .context("failed to remove file from git index")?;
            } else {
                index
                    .add_path(relative_path)
                    .context("failed to add file to git index")?;
            }
            index
                .write()
                .context("failed to write git repository index")?;
        }

        let tree_id = index
            .write_tree()
            .context("failed to write git repository index tree")?;
        let tree = repository
            .find_tree(tree_id)
            .context("failed to find tree object in git repository")?;

        let empty = repository
            .is_empty()
            .context("unable to check git repository empty status")?;

        if empty {
            repository.commit(Some(refname), &signature, &signature, message, &tree, &[])
        } else {
            let oid = repository
                .refname_to_id(refname)
                .context(format!("failed to map {refname} to git id"))?;
            let parent = repository
                .find_commit(oid)
                .context(format!("failed to find {refname} commit"))?;

            repository.commit(
                Some(refname),
                &signature,
                &signature,
                message,
                &tree,
                &[&parent],
            )
        }
        .context("failed to create git commit")?;
        Ok(())
    }

    /// Best-effort undo of any staging of `relative_paths` after a failed
    /// commit: drop in-memory changes to the git index and reset the
    /// paths' index entries to `HEAD`.
    fn discard_staged(repository: &Repository, relative_paths: &[PathBuf]) {
        if relative_paths.is_empty() {
            return;
        }
        match repository.index() {
            Ok(mut index) => {
                if let Err(err) = index.read(true) {
                    warn!("failed to reload git index after failed commit: {}", err);
                }
            }
            Err(err) => warn!("failed to retrieve git index after failed commit: {}", err),
        }
        if let Ok(head) = repository.head().and_then(|head| head.peel_to_commit()) {
            if let Err(err) = repository.reset_default(Some(head.as_object()), relative_paths) {
                warn!("failed to unstage files after failed commit: {}", err);
            }
        }
    }

    /// Update information necessary for serving the repository in "dumb"
    /// mode.
    fn update_server_info(&self) -> Result<()> {
        // Neither the git2 crate nor libgit2 itself seem to provide similar
        // functionality, so we have to fall back to just running the
        // command.
        let status = std::process::Command::new("git")
            .current_dir(&self.root)
            .arg("update-server-info")
            .status()
            .context("failed to run git update-server-info")?;

        ensure!(status.success(), "git update-server-info failed");
        Ok(())
    }

    /// Ensure that an initial git commit exists.
    async fn ensure_has_commit(&mut self) -> Result<()> {
        let empty = self
            .repository
            .lock()
            .await
            .is_empty()
            .context("unable to check git repository empty status")?;

        if empty {
            self.add_and_commit(
                std::iter::empty::<PathBuf>(),
                "Create new repository for cargo registry",
            )
            .await
            .context("failed to create initial git commit")?;
        }
        Ok(())
    }

    /// Ensure that a valid `config.json` exists and that it is up-to-date
    /// with the given public URL (rewritten and committed if it changed).
    async fn ensure_config(&mut self, public_url: &PublicUrl) -> Result<()> {
        let path = self.root.join("config.json");
        let dl = format!(
            "{}/api/v1/crates/{{crate}}/{{version}}/download",
            public_url
        );
        let api = public_url.to_string();
        let result = OpenOptions::new().read(true).write(true).open(&path);
        match result {
            Ok(file) => {
                let mut config =
                    from_reader::<_, Config>(&file).context("failed to parse config.json")?;
                if config.dl != dl || config.api.as_ref() != Some(&api) {
                    config.dl = dl;
                    config.api = Some(api);

                    let file = OpenOptions::new()
                        .write(true)
                        .truncate(true)
                        .open(&path)
                        .context("failed to reopen config.json")?;
                    to_writer_pretty(&file, &config).context("failed to update config.json")?;

                    self.add_and_commit(vec!["config.json"], "Update config.json")
                        .await
                        .context("failed to stage and commit config.json")?;
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                let file = File::create(&path).context("failed to create config.json")?;
                let config = Config { dl, api: Some(api) };
                to_writer_pretty(&file, &config).context("failed to write config.json")?;

                self.add_and_commit(vec!["config.json"], "Add initial config.json")
                    .await
                    .context("failed to stage and commit config.json")?;
            }
            Err(err) => return Err(err).context("failed to open/create config.json"),
        }
        Ok(())
    }

    /// Retrieve the path to the index' root directory.
    #[inline]
    pub fn root(&self) -> &Path {
        &self.root
    }
}

/// Handle a request from a git client.
pub async fn handle_git<S, B>(
    mirror_path: PathBuf,
    path_tail: Tail,
    method: http::Method,
    content_type: Option<String>,
    remote: Option<SocketAddr>,
    mut body: S,
    query: String,
) -> Result<warp::reply::Response>
where
    S: Stream<Item = Result<B, warp::Error>> + Send + Unpin + 'static,
    B: bytes::Buf + Sized,
{
    let remote = remote
        .map(|r| r.ip().to_string())
        .unwrap_or_else(|| "127.0.0.1".to_string());

    // Run "git http-backend"
    let mut cmd = Command::new("git");
    cmd.arg("http-backend");

    // Clear environment variables, and set needed variables
    // See: https://git-scm.com/docs/git-http-backend
    cmd.env_clear();
    cmd.env("GIT_PROJECT_ROOT", mirror_path);
    cmd.env("PATH_INFO", format!("/{}", path_tail.as_str()));

    cmd.env("REQUEST_METHOD", method.as_str());
    cmd.env("QUERY_STRING", query);
    cmd.env("REMOTE_USER", "");
    cmd.env("REMOTE_ADDR", remote);
    if let Some(content_type) = content_type {
        cmd.env("CONTENT_TYPE", content_type);
    }
    cmd.env("GIT_HTTP_EXPORT_ALL", "true");
    cmd.stderr(Stdio::inherit());
    cmd.stdout(Stdio::piped());
    cmd.stdin(Stdio::piped());

    let p = cmd.spawn()?;

    // Handle sending git client body to http-backend, if any
    let mut git_input = p.stdin.expect("Process should always have stdin");
    while let Some(Ok(mut buf)) = body.next().await {
        git_input.write_all_buf(&mut buf).await?;
    }

    // Collect headers from git CGI output
    let mut git_output = BufReader::new(p.stdout.expect("Process should always have stdout"));
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        git_output.read_line(&mut line).await?;

        let line = line.trim_end();
        if line.is_empty() {
            break;
        }

        if let Some((key, value)) = line.split_once(": ") {
            headers.insert(key.to_string(), value.to_string());
        }
    }

    // Stream the rest of the CGI output as the response body, so data is
    // not fully loaded into memory.
    let mut resp = warp::reply::stream(ReaderStream::new(git_output)).into_response();
    // Add headers to response (except for Status, which is the "200 OK" line)
    for (key, val) in headers {
        if key == "Status" {
            let code = val
                .get(..3)
                .with_context(|| format!("invalid CGI Status header: {val:?}"))?;
            *resp.status_mut() = http::StatusCode::from_bytes(code.as_bytes())?;
        } else {
            resp.headers_mut().insert(
                http::header::HeaderName::from_bytes(key.as_bytes())?,
                http::header::HeaderValue::from_str(&val)?,
            );
        }
    }

    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::Write as _;
    use std::str::FromStr;

    use git2::RepositoryState;
    use git2::StatusOptions;
    use git2::StatusShow;

    use tempfile::tempdir;

    fn features(pairs: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.iter().map(|s| s.to_string()).collect()))
            .collect()
    }

    #[test]
    fn split_features_moves_namespaced_and_weak_features() {
        let (plain, features2) = Entry::split_features(features(&[
            ("default", &["std"]),
            ("std", &[]),
            ("derive", &["serde/derive"]),
            ("serde", &["dep:serde"]),
            ("weak", &["std", "tokio?/rt"]),
        ]));
        assert_eq!(
            plain,
            features(&[
                ("default", &["std"]),
                ("std", &[]),
                ("derive", &["serde/derive"])
            ])
        );
        assert_eq!(
            features2,
            Some(features(&[
                ("serde", &["dep:serde"]),
                ("weak", &["std", "tokio?/rt"])
            ]))
        );

        let (plain, features2) = Entry::split_features(features(&[("a", &["b", "c/d"])]));
        assert_eq!(plain, features(&[("a", &["b", "c/d"])]));
        assert_eq!(features2, None);
    }

    #[test]
    fn entry_new_fields_round_trip() {
        let line = r#"{"name":"foo","vers":"1.0.0","deps":[],"cksum":"abc","features":{"std":[]},"yanked":false,"links":null,"features2":{"serde":["dep:serde"]},"v":2,"rust_version":"1.70"}"#;
        let entry = from_str::<Entry>(line).unwrap();
        assert_eq!(entry.v, Some(2));
        assert_eq!(entry.rust_version.as_deref(), Some("1.70"));
        assert_eq!(
            entry.features2,
            Some(features(&[("serde", &["dep:serde"])]))
        );
        assert_eq!(to_string(&entry).unwrap(), line);
    }

    #[test]
    fn legacy_entry_loads_and_serializes_unchanged() {
        let line = r#"{"name":"foo","vers":"1.0.0","deps":[],"cksum":"abc","features":{},"yanked":false,"links":null}"#;
        let entry = from_str::<Entry>(line).unwrap();
        assert_eq!(entry.v, None);
        assert_eq!(entry.features2, None);
        assert_eq!(entry.rust_version, None);
        assert_eq!(to_string(&entry).unwrap(), line);
    }

    #[tokio::test]
    async fn empty_index_repository() {
        let root = tempdir().unwrap();
        let addr = SocketAddr::from_str("192.168.0.1:9999").unwrap();
        let index = Index::new(root.as_ref(), &addr.into()).await.unwrap();
        let repository = index.repository.lock().await;
        assert_eq!(repository.state(), RepositoryState::Clean);
        assert!(repository.head().is_ok());

        let file = index.root.join("config.json");
        let config = File::open(file).unwrap();
        let config = from_reader::<_, Config>(&config).unwrap();

        assert_eq!(
            config.dl,
            "http://192.168.0.1:9999/api/v1/crates/{crate}/{version}/download"
        );
        assert_eq!(config.api, Some("http://192.168.0.1:9999".to_string()));
    }

    #[tokio::test]
    async fn prepopulated_index_repository() {
        let root = tempdir().unwrap();
        let mut file = File::create(root.as_ref().join("config.json")).unwrap();
        // We always assume some valid JSON in the config.
        file.write_all(br#"{"dl":"foobar"}"#).unwrap();

        let addr = SocketAddr::from_str("254.0.0.0:1").unwrap();
        let index = Index::new(root.as_ref(), &addr.into()).await.unwrap();
        let repository = index.repository.lock().await;

        assert_eq!(repository.state(), RepositoryState::Clean);
        assert!(repository.head().is_ok());

        let file = index.root.join("config.json");
        let config = File::open(file).unwrap();
        let config = from_reader::<_, Config>(&config).unwrap();

        assert_eq!(
            config.dl,
            "http://254.0.0.0:1/api/v1/crates/{crate}/{version}/download"
        );
        assert_eq!(config.api, Some("http://254.0.0.0:1".to_string()));
    }

    fn read_config(root: &Path) -> Config {
        let file = File::open(root.join("config.json")).unwrap();
        from_reader::<_, Config>(&file).unwrap()
    }

    /// `--public-url https://crates.example.org` is advertised verbatim.
    #[tokio::test]
    async fn public_url_hostname_in_config() {
        let root = tempdir().unwrap();
        let url: PublicUrl = "https://crates.example.org".parse().unwrap();
        let _index = Index::new(root.as_ref(), &url).await.unwrap();

        let config = read_config(root.as_ref());
        assert_eq!(
            config.dl,
            "https://crates.example.org/api/v1/crates/{crate}/{version}/download"
        );
        assert_eq!(config.api, Some("https://crates.example.org".to_string()));
    }

    /// With TLS and no explicit public URL the default scheme is https.
    #[tokio::test]
    async fn tls_default_public_url_in_config() {
        let root = tempdir().unwrap();
        let addr = SocketAddr::from_str("10.1.2.3:8443").unwrap();
        let url = PublicUrl::from_socket_addr(&addr, true);
        let _index = Index::new(root.as_ref(), &url).await.unwrap();

        let config = read_config(root.as_ref());
        assert_eq!(
            config.dl,
            "https://10.1.2.3:8443/api/v1/crates/{crate}/{version}/download"
        );
        assert_eq!(config.api, Some("https://10.1.2.3:8443".to_string()));
    }

    /// Restarting with a different public URL rewrites and commits
    /// `config.json`, leaving a clean working tree.
    #[tokio::test]
    async fn changed_public_url_updates_and_commits_config() {
        let root = tempdir().unwrap();
        let addr = SocketAddr::from_str("127.0.0.1:5000").unwrap();
        {
            let _index = Index::new(root.as_ref(), &PublicUrl::from(addr))
                .await
                .unwrap();
        }
        assert_eq!(
            read_config(root.as_ref()).api,
            Some("http://127.0.0.1:5000".to_string())
        );

        let url: PublicUrl = "https://crates.example.org".parse().unwrap();
        let index = Index::new(root.as_ref(), &url).await.unwrap();
        let config = read_config(root.as_ref());
        assert_eq!(config.api, Some("https://crates.example.org".to_string()));
        assert_eq!(
            config.dl,
            "https://crates.example.org/api/v1/crates/{crate}/{version}/download"
        );

        let repository = index.repository.lock().await;
        let head = repository.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(head.message().unwrap(), "Update config.json");
        let mut opts = StatusOptions::new();
        opts.include_untracked(true);
        let statuses = repository.statuses(Some(&mut opts)).unwrap();
        assert!(
            statuses
                .iter()
                .all(|s| s.path().ok() != Some("config.json")),
            "config.json not committed"
        );
    }

    /// Test that we can create an `Index` in the same registry directory
    /// multiple times without problems.
    #[tokio::test]
    async fn recreate_index() {
        let root = tempdir().unwrap();
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();

        {
            let _index = Index::new(root.path(), &PublicUrl::from(addr))
                .await
                .unwrap();
        }

        {
            let _index = Index::new(root.path(), &PublicUrl::from(addr))
                .await
                .unwrap();
        }
    }

    /// Check that the Git repository contained in our index has no
    /// untracked files.
    #[tokio::test]
    async fn no_untracked_files() {
        let root = tempdir().unwrap();
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let index = Index::new(root.path(), &PublicUrl::from(addr))
            .await
            .unwrap();
        let repository = index.repository.lock().await;

        // The repository should be clean.
        assert_eq!(repository.state(), RepositoryState::Clean);

        let mut options = StatusOptions::new();
        options
            .show(StatusShow::IndexAndWorkdir)
            .include_untracked(true)
            .include_ignored(true)
            .include_unmodified(false);

        let statuses = repository.statuses(Some(&mut options)).unwrap();
        assert_eq!(statuses.len(), 0);
    }
}
