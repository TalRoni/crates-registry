//! Yank / unyank support for published crate versions (issue #53).
//!
//! Implements the cargo Web API endpoints
//! `DELETE /api/v1/crates/{name}/{version}/yank` and
//! `PUT /api/v1/crates/{name}/{version}/unyank` by flipping the `yanked`
//! flag of the matching entry in the crate's index file and committing
//! the change to the index git repository.

use std::fmt::Display;
use std::fmt::Formatter;
use std::fmt::Result as FmtResult;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::ensure;
use anyhow::Context as _;
use anyhow::Result;

use serde_json::from_str;
use serde_json::to_string;

use tracing::warn;

use crate::index::Entry;
use crate::index::Index;
use crate::publish::crate_path;
use crate::publish::index_file_name;
use crate::publish::is_valid_crate_name;
use crate::publish::is_valid_crate_version;
use crate::publish::write_file_atomically;

/// The requested crate or crate version does not exist in the index.
///
/// Mapped to `404 Not Found` (with a cargo-format JSON error body) by
/// the server's rejection handler.
#[derive(Debug)]
pub(crate) struct NotFound(pub(crate) String);

impl Display for NotFound {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotFound {}

/// Set the `yanked` flag of version `vers` of crate `name` to `yanked`.
///
/// The read-modify-write of the crate's index file and the git commit
/// happen under the index's publish lock, so a concurrent publish (or
/// yank) of the same crate cannot lose this update or vice versa. The
/// work runs on its own task so that a client disconnect cannot cancel
/// it half-way between writing the index file and committing it.
///
/// The operation is idempotent: if the version is already in the
/// requested state, nothing is written or committed and `Ok` is
/// returned.
pub async fn set_yanked(index: Arc<Index>, name: String, vers: String, yanked: bool) -> Result<()> {
    // Validate before building any file system path from the input
    // (same checks as publish/download, see issue #27).
    ensure!(
        is_valid_crate_name(&name),
        "crate name '{}' is invalid: only ASCII alphanumeric characters, '-', and '_' are allowed",
        name
    );
    ensure!(
        is_valid_crate_version(&vers),
        "crate version '{}' is invalid: only ASCII alphanumeric characters, '-', '_', '.', and '+' are allowed",
        vers
    );

    crate::critical::spawn(set_yanked_locked(index, name, vers, yanked))
        .await
        .context("yank task failed")?
}

async fn set_yanked_locked(
    index: Arc<Index>,
    name: String,
    vers: String,
    yanked: bool,
) -> Result<()> {
    let relative_path = crate_path(&name).join(index_file_name(&name));
    let path: PathBuf = index.root().join(&relative_path);

    let _publish_guard = index.lock_publish().await?;

    let previous = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(NotFound(format!("crate '{}' does not exist", name)).into())
        }
        Err(err) => return Err(err).with_context(|| format!("failed to read {}", path.display())),
    };

    let Some(updated) = toggle_yanked(&previous, &name, &vers, yanked)
        .with_context(|| format!("failed to parse index file {}", path.display()))?
    else {
        return Err(NotFound(format!(
            "crate '{}' does not have a version '{}'",
            name, vers
        ))
        .into());
    };

    if updated == previous {
        // Already in the requested state.
        return Ok(());
    }

    write_file_atomically(&path, updated.as_bytes())?;

    let action = if yanked { "Yank" } else { "Unyank" };
    if let Err(err) = index
        .add_and_commit(
            vec![&relative_path],
            &format!("{} {} in version {}", action, name, vers),
        )
        .await
        .with_context(|| format!("failed to commit {}", path.display()))
    {
        if let Err(restore_err) = write_file_atomically(&path, previous.as_bytes()) {
            warn!(
                "failed to restore index file {} after failed yank commit: {:#}",
                path.display(),
                restore_err
            );
        }
        return Err(err);
    }
    Ok(())
}

/// Return `contents` (the text of a crate index file) with the `yanked`
/// flag of every entry for `name`@`vers` set to `yanked`, or `None` if
/// there is no such entry.
///
/// Lines that are not affected are kept byte-for-byte, so only the
/// yanked version's line changes in the commit. The crate name is
/// compared ASCII case-insensitively, since the index file is keyed on
/// the lowercased name (issue #48).
fn toggle_yanked(contents: &str, name: &str, vers: &str, yanked: bool) -> Result<Option<String>> {
    let mut found = false;
    let mut lines = Vec::new();
    for line in contents.split('\n') {
        if line.trim().is_empty() {
            lines.push(line.to_string());
            continue;
        }
        let mut entry = from_str::<Entry>(line)?;
        if entry.vers == vers && entry.name.eq_ignore_ascii_case(name) {
            found = true;
            if entry.yanked != yanked {
                entry.yanked = yanked;
                lines.push(to_string(&entry)?);
                continue;
            }
        }
        lines.push(line.to_string());
    }
    Ok(found.then(|| lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;

    use git2::Repository;
    use tempfile::tempdir;

    const LINE_A: &str = r#"{"name":"Foo","vers":"1.0.0","deps":[],"cksum":"a","features":{},"yanked":false,"links":null}"#;
    const LINE_B: &str = r#"{"name":"Foo","vers":"1.1.0","deps":[],"cksum":"b","features":{},"yanked":false,"links":null,"rust_version":"1.70"}"#;

    #[test]
    fn toggle_yanked_changes_only_matching_line() {
        let contents = format!("{}\n{}", LINE_A, LINE_B);
        let updated = toggle_yanked(&contents, "foo", "1.1.0", true)
            .unwrap()
            .unwrap();
        let lines: Vec<_> = updated.lines().collect();
        assert_eq!(lines[0], LINE_A);
        assert_eq!(
            lines[1],
            LINE_B.replace("\"yanked\":false", "\"yanked\":true")
        );

        let reverted = toggle_yanked(&updated, "Foo", "1.1.0", false)
            .unwrap()
            .unwrap();
        assert_eq!(reverted, contents);
    }

    #[test]
    fn toggle_yanked_is_idempotent() {
        let contents = format!("{}\n{}", LINE_A, LINE_B);
        let unchanged = toggle_yanked(&contents, "foo", "1.0.0", false)
            .unwrap()
            .unwrap();
        assert_eq!(unchanged, contents);
    }

    #[test]
    fn toggle_yanked_reports_missing_version() {
        let contents = format!("{}\n{}", LINE_A, LINE_B);
        assert!(toggle_yanked(&contents, "foo", "9.9.9", true)
            .unwrap()
            .is_none());
        assert!(toggle_yanked(&contents, "bar", "1.0.0", true)
            .unwrap()
            .is_none());
    }

    async fn index_with_crate() -> (tempfile::TempDir, Arc<Index>, PathBuf) {
        let root = tempdir().unwrap();
        let addr: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
        let index = Arc::new(Index::new(root.path(), &addr.into()).await.unwrap());
        let relative = crate_path("Foo").join(index_file_name("Foo"));
        let path = index.root().join(&relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("{}\n{}", LINE_A, LINE_B)).unwrap();
        index
            .add_and_commit(vec![&relative], "Add Foo")
            .await
            .unwrap();
        (root, index, relative)
    }

    fn head_message(index: &Index) -> String {
        let repo = Repository::open(index.root()).unwrap();
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        head.message().unwrap().to_string()
    }

    fn committed(index: &Index, relative: &std::path::Path) -> String {
        let repo = Repository::open(index.root()).unwrap();
        let tree = repo.head().unwrap().peel_to_tree().unwrap();
        let blob = repo
            .find_blob(tree.get_path(relative).unwrap().id())
            .unwrap();
        String::from_utf8(blob.content().to_vec()).unwrap()
    }

    fn yanked_flags(contents: &str) -> Vec<(String, bool)> {
        contents
            .lines()
            .map(|l| {
                let e = from_str::<Entry>(l).unwrap();
                (e.vers, e.yanked)
            })
            .collect()
    }

    #[tokio::test]
    async fn yank_and_unyank_are_committed() {
        let (_root, index, relative) = index_with_crate().await;

        set_yanked(index.clone(), "foo".into(), "1.0.0".into(), true)
            .await
            .unwrap();
        assert_eq!(head_message(&index), "Yank foo in version 1.0.0");
        assert_eq!(
            yanked_flags(&committed(&index, &relative)),
            vec![("1.0.0".into(), true), ("1.1.0".into(), false)]
        );

        // Idempotent: no new commit for a repeated yank.
        let repo = Repository::open(index.root()).unwrap();
        let before = repo.head().unwrap().target().unwrap();
        set_yanked(index.clone(), "foo".into(), "1.0.0".into(), true)
            .await
            .unwrap();
        assert_eq!(repo.head().unwrap().target().unwrap(), before);

        set_yanked(index.clone(), "Foo".into(), "1.0.0".into(), false)
            .await
            .unwrap();
        assert_eq!(head_message(&index), "Unyank Foo in version 1.0.0");
        assert_eq!(
            yanked_flags(&committed(&index, &relative)),
            vec![("1.0.0".into(), false), ("1.1.0".into(), false)]
        );
    }

    #[tokio::test]
    async fn unknown_crate_or_version_is_not_found() {
        let (_root, index, _relative) = index_with_crate().await;

        let err = set_yanked(index.clone(), "nope".into(), "1.0.0".into(), true)
            .await
            .unwrap_err();
        assert!(err.downcast_ref::<NotFound>().is_some(), "{:#}", err);

        let err = set_yanked(index.clone(), "foo".into(), "9.9.9".into(), true)
            .await
            .unwrap_err();
        assert!(err.downcast_ref::<NotFound>().is_some(), "{:#}", err);
    }

    #[tokio::test]
    async fn invalid_name_or_version_is_rejected() {
        let (_root, index, _relative) = index_with_crate().await;

        let err = set_yanked(index.clone(), "../../etc".into(), "1.0.0".into(), true)
            .await
            .unwrap_err();
        assert!(err.downcast_ref::<NotFound>().is_none());
        assert!(err.to_string().contains("invalid"));

        let err = set_yanked(index.clone(), "foo".into(), "../1.0.0".into(), true)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("invalid"));
    }

    /// Concurrent yanks of different versions of the same crate must
    /// all be kept (no lost read-modify-write update).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_yanks_are_all_kept() {
        let (_root, index, relative) = index_with_crate().await;
        let a = tokio::spawn(set_yanked(
            index.clone(),
            "foo".into(),
            "1.0.0".into(),
            true,
        ));
        let b = tokio::spawn(set_yanked(
            index.clone(),
            "foo".into(),
            "1.1.0".into(),
            true,
        ));
        a.await.unwrap().unwrap();
        b.await.unwrap().unwrap();
        assert_eq!(
            yanked_flags(&committed(&index, &relative)),
            vec![("1.0.0".into(), true), ("1.1.0".into(), true)]
        );
    }
}
