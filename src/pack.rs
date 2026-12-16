use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{anyhow, bail, Context, Result};
use tar::Archive;
use tempfile::TempDir;
use thiserror::Error;
use tracing::{debug, info};

use crate::{
    cli::PackArgs,
    rustup::{download_latest, download_pinned_rust_version, ChannelHistoryFile},
};

pub async fn pack(pack_args: PackArgs) -> Result<()> {
    let root_registry = TempDir::new()?;
    debug!("Root registry: {}", root_registry.path().display());
    if !pack_args.rust_versions.is_empty() {
        download_pinned_rust_version(root_registry.path(), &pack_args).await?;
    } else {
        download_latest(root_registry.path(), &pack_args).await?;
    }

    info!(
        "Collect file installations to the pack file: {}",
        pack_args.pack_file.display()
    );

    let tar_file = File::create(&pack_args.pack_file)?;
    // let enc = GzEncoder::new(tar_gz, Compression::none());
    let mut tar = tar::Builder::new(tar_file);
    tar.append_dir_all(".", root_registry.path())?;

    info!("The packing finished");
    Ok(())
}

/// Serializes unpacks within this process (a concurrent `unpack` CLI run
/// against the same root as a running server is not covered), so two concurrent
/// `/api/load-pack-file` uploads can't interleave their validate/commit
/// phases (e.g. both deciding a file is "new" and both moving it in).
static UNPACK_LOCK: Mutex<()> = Mutex::new(());

/// The registry already has a toolchain file at this path and the pack
/// would change it. Published toolchain versions are immutable (issue #5).
#[derive(Debug, Error)]
#[error(
    "toolchain file(s) already exist in the registry with different content and cannot be \
     overwritten (published versions are immutable): {}",
    .0.join(", ")
)]
pub struct AlreadyExistsConflict(pub Vec<String>);

/// Every toolchain file and history entry in the pack is already present.
#[derive(Debug, Error)]
#[error(
    "the toolchain version(s) in this pack file already exist in the registry; \
     nothing new to unpack"
)]
pub struct AlreadyPublished;

/// What a staged (extracted) file means for the live registry.
#[derive(Debug, PartialEq, Eq)]
enum FileAction {
    /// Doesn't exist in the registry yet: move it in.
    New,
    /// Already in the registry with identical bytes: leave the registry copy untouched.
    Identical,
    /// A "latest" pointer (e.g. `dist/channel-rust-stable.toml`, `rustup-init`)
    /// that is meant to move forward: replaced atomically via rename.
    ReplacePointer,
}

/// `mirror-<channel>-history.toml` files at the root of the pack. They are
/// merged into the registry's copy instead of replacing it; replacing it is
/// exactly what dropped previously unpacked platforms (issue #5).
fn is_history_file(rel: &Path) -> bool {
    rel.parent() == Some(Path::new(""))
        && rel
            .to_str()
            .is_some_and(|name| name.starts_with("mirror-") && name.ends_with("-history.toml"))
}

/// Files that point at the "current" release rather than belonging to one
/// toolchain version: the moving channel manifests
/// `dist/channel-rust-{stable,beta,nightly}.toml` and
/// `dist/channel-rust-<major>.<minor>.toml` (upstream re-points e.g. `1.72`
/// from 1.72.0 to 1.72.1), their `.sha256` files, `rustup/release-stable.toml`
/// and the `rustup/dist/<platform>/rustup-init` copies. Everything else,
/// including the fully pinned `dist/channel-rust-<x.y.z>.toml`,
/// `dist/<date>/...` and `rustup/archive/<version>/...`, belongs to exactly
/// one version and is immutable once unpacked.
fn is_pointer_file(rel: &Path) -> bool {
    let parts: Vec<&str> = rel.iter().filter_map(|c| c.to_str()).collect();
    match parts.as_slice() {
        ["dist", name] => {
            let name = name.strip_suffix(".sha256").unwrap_or(name);
            let Some(channel) = name
                .strip_prefix("channel-rust-")
                .and_then(|n| n.strip_suffix(".toml"))
            else {
                return false;
            };
            matches!(channel, "stable" | "beta" | "nightly") || is_major_minor(channel)
        }
        ["rustup", "release-stable.toml"] => true,
        ["rustup", "dist", ..] => true,
        _ => false,
    }
}

/// `1.72` (but not `1.72.0`).
fn is_major_minor(channel: &str) -> bool {
    let parts: Vec<&str> = channel.split('.').collect();
    parts.len() == 2
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Only these areas of the registry root may be written by an unpack; the
/// rest of the root (`index/`, `crates/`, `token.txt`, ...) is off limits.
fn is_allowed_pack_path(rel: &Path) -> bool {
    is_history_file(rel) || rel.starts_with("dist") || rel.starts_with("rustup")
}

/// Every existing ancestor of `rel` inside `root` must be a real directory
/// (not a file or symlink), and an existing `rel` must be a regular file;
/// otherwise the commit would fail halfway through.
fn check_destination(root: &Path, rel: &Path) -> Result<()> {
    let mut cur = root.to_path_buf();
    let components: Vec<_> = rel.components().collect();
    for (i, component) in components.iter().enumerate() {
        cur.push(component);
        let meta = match fs::symlink_metadata(&cur) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let is_last = i + 1 == components.len();
        let ok = if is_last {
            meta.file_type().is_file()
        } else {
            meta.file_type().is_dir()
        };
        if !ok {
            bail!(
                "cannot unpack {}: {} already exists in the registry with a different type",
                rel.display(),
                cur.strip_prefix(root)?.display()
            );
        }
    }
    Ok(())
}

/// Byte-for-byte comparison without loading (possibly very large)
/// toolchain tarballs into memory.
fn files_equal(a: &Path, b: &Path) -> Result<bool> {
    if fs::metadata(a)?.len() != fs::metadata(b)?.len() {
        return Ok(false);
    }
    let mut ra = BufReader::new(File::open(a)?);
    let mut rb = BufReader::new(File::open(b)?);
    let mut buf_a = vec![0u8; 64 * 1024];
    let mut buf_b = vec![0u8; 64 * 1024];
    loop {
        let n = ra.read(&mut buf_a)?;
        if n == 0 {
            return Ok(true);
        }
        rb.read_exact(&mut buf_b[..n])?;
        if buf_a[..n] != buf_b[..n] {
            return Ok(false);
        }
    }
}

/// Recursively list regular files under `dir` as paths relative to `base`.
/// Anything that isn't a regular file or directory (symlinks, devices, ...)
/// is rejected: `pack` never produces them and moving them into the
/// registry could point outside it.
fn staged_files(base: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let file_type = fs::symlink_metadata(&path)?.file_type();
        if file_type.is_dir() {
            staged_files(base, &path, out)?;
        } else if file_type.is_file() {
            out.push(path.strip_prefix(base)?.to_path_buf());
        } else {
            bail!(
                "pack file contains an unsupported entry (only regular files and directories are allowed): {}",
                path.strip_prefix(base)?.display()
            );
        }
    }
    Ok(())
}

/// Merge `incoming` history into `existing`: for each date, keep every file
/// already recorded and append the newly listed ones. Returns the number of
/// file entries added.
fn merge_history(existing: &mut ChannelHistoryFile, incoming: ChannelHistoryFile) -> usize {
    let mut added = 0;
    let mut dates: Vec<_> = incoming.versions.into_iter().collect();
    dates.sort();
    for (date, files) in dates {
        let recorded = existing.versions.entry(date).or_default();
        for file in files {
            if !recorded.contains(&file) {
                recorded.push(file);
                added += 1;
            }
        }
    }
    added
}

fn read_history(path: &Path) -> Result<ChannelHistoryFile> {
    let data = fs::read_to_string(path)?;
    toml::from_str(&data).with_context(|| format!("invalid history file {}", path.display()))
}

/// Write `contents` to `dest` atomically (temp file in the same directory,
/// then a single rename), so readers never see a half-written file.
fn write_atomic(dest: &Path, contents: &str) -> Result<()> {
    let dir = dest
        .parent()
        .ok_or_else(|| anyhow!("no parent for {}", dest.display()))?;
    let mut tmp = tempfile::Builder::new().prefix(".tmp-").tempfile_in(dir)?;
    tmp.write_all(contents.as_bytes())?;
    tmp.as_file().sync_all()?;
    // `tempfile` creates files as 0600; keep served files world-readable
    // like the rest of the unpacked tree.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o644))?;
    }
    tmp.persist(dest)?;
    Ok(())
}

/// Move one staged file to `dst` in a single step. `rename` is atomic when
/// staging and destination share a filesystem; if they don't (e.g.
/// `root/dist` is a separate mount or a symlink to one), copy into a temp
/// file next to `dst` and rename that instead, so `dst` still appears in a
/// single step.
fn move_file(src: &Path, dst: &Path) -> Result<()> {
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    let dir = dst
        .parent()
        .ok_or_else(|| anyhow!("no parent for {}", dst.display()))?;
    let mut tmp = tempfile::Builder::new().prefix(".tmp-").tempfile_in(dir)?;
    io::copy(&mut File::open(src)?, tmp.as_file_mut())?;
    tmp.as_file().sync_all()?;
    tmp.as_file()
        .set_permissions(fs::metadata(src)?.permissions())?;
    tmp.persist(dst)?;
    Ok(())
}

/// Move the immutable part of `rel` from staging into the registry. When the
/// destination directory doesn't exist yet, e.g. a brand-new `dist/<date>/`
/// version folder, the whole subtree is moved in one rename (unless it holds
/// pointer files, which are committed last). Otherwise only files the plan
/// marked `New` are moved; existing version files are never opened for
/// writing.
fn commit_tree(
    staging: &Path,
    rel: &Path,
    root: &Path,
    plan: &HashMap<PathBuf, FileAction>,
) -> Result<()> {
    let src = staging.join(rel);
    let dst = root.join(rel);
    if src.is_dir() {
        if !dst.exists() {
            let holds_pointer = plan
                .keys()
                .any(|p| p.starts_with(rel) && is_pointer_file(p));
            if !holds_pointer && fs::rename(&src, &dst).is_ok() {
                return Ok(());
            }
            fs::create_dir_all(&dst)?;
        }
        for entry in fs::read_dir(&src)? {
            let child = rel.join(entry?.file_name());
            commit_tree(staging, &child, root, plan)?;
        }
        return Ok(());
    }
    if plan.get(rel) == Some(&FileAction::New) && !is_pointer_file(rel) {
        move_file(&src, &dst)?;
    }
    Ok(())
}

/// Synchronous, blocking implementation of the unpack. Kept separate from
/// `unpack()` so it can be run on a blocking thread pool via
/// `tokio::task::spawn_blocking` instead of blocking the async executor.
///
/// The pack is first extracted into a staging directory inside
/// `root_registry` (same filesystem, so moves are single renames), then
/// validated as a whole before anything in the registry is touched:
///
/// * a version file that already exists with different content rejects the
///   whole pack with an "already exist" error;
/// * a pack that adds nothing new (a re-publish of what's already there) is
///   rejected with an "already exist" error;
/// * history files are merged, never replaced, so unpacking a new platform
///   for an existing version keeps the platforms unpacked before (issue #5).
fn unpack_blocking(packed_file: &Path, root_registry: &Path) -> Result<()> {
    fs::create_dir_all(root_registry)?;
    let _guard = UNPACK_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let staging = tempfile::Builder::new()
        .prefix(".unpack-staging-")
        .tempdir_in(root_registry)?;
    let mut archive = Archive::new(File::open(packed_file)?);
    archive.unpack(staging.path())?;

    let mut files = Vec::new();
    staged_files(staging.path(), staging.path(), &mut files)?;
    files.sort();

    // Validate: decide what to do with every file before touching the registry.
    let mut plan = HashMap::new();
    let mut conflicts = Vec::new();
    let mut histories = Vec::new();
    let mut new_version_files = 0usize;
    for rel in files {
        let dest = root_registry.join(&rel);
        if !is_allowed_pack_path(&rel) {
            bail!(
                "pack file contains {}, outside of the toolchain areas (dist/, rustup/, mirror-*-history.toml)",
                rel.display()
            );
        }
        check_destination(root_registry, &rel)?;
        if is_history_file(&rel) {
            histories.push(rel);
            continue;
        }
        let action = if !dest.exists() {
            if !is_pointer_file(&rel) {
                new_version_files += 1;
            }
            FileAction::New
        } else if files_equal(&staging.path().join(&rel), &dest)? {
            FileAction::Identical
        } else if is_pointer_file(&rel) {
            FileAction::ReplacePointer
        } else {
            conflicts.push(rel.display().to_string());
            continue;
        };
        plan.insert(rel, action);
    }
    if !conflicts.is_empty() {
        return Err(AlreadyExistsConflict(conflicts).into());
    }

    let mut merged_histories = Vec::new();
    let mut new_history_entries = 0usize;
    for rel in histories {
        let incoming = read_history(&staging.path().join(&rel))?;
        let dest = root_registry.join(&rel);
        let mut existing = if dest.exists() {
            read_history(&dest)?
        } else {
            ChannelHistoryFile {
                versions: HashMap::new(),
            }
        };
        new_history_entries += merge_history(&mut existing, incoming);
        merged_histories.push((dest, toml::to_string_pretty(&existing)?));
    }

    if new_version_files == 0 && new_history_entries == 0 {
        return Err(AlreadyPublished.into());
    }

    // Commit in three passes so readers never see a reference to a file
    // that isn't there yet: (1) immutable version files, (2) "latest"
    // pointer files (sorted, so each manifest's `.sha256` follows it
    // immediately), (3) history files.
    for entry in fs::read_dir(staging.path())? {
        let rel = PathBuf::from(entry?.file_name());
        commit_tree(staging.path(), &rel, root_registry, &plan)?;
    }
    let mut pointers: Vec<&PathBuf> = plan
        .iter()
        .filter(|(rel, action)| {
            is_pointer_file(rel) && matches!(action, FileAction::New | FileAction::ReplacePointer)
        })
        .map(|(rel, _)| rel)
        .collect();
    pointers.sort();
    for rel in pointers {
        let dst = root_registry.join(rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        move_file(&staging.path().join(rel), &dst)?;
    }
    for (dest, contents) in merged_histories {
        write_atomic(&dest, &contents)?;
    }
    Ok(())
}

pub async fn unpack(packed_file: &Path, root_registry: &Path) -> Result<()> {
    info!(
        "Unpacking file installations...\n
        Packed file: {}\n
        Registry: {}",
        packed_file.display(),
        root_registry.display()
    );

    // `unpack_blocking` performs synchronous file I/O (opening the tar and
    // extracting potentially many/large entries), which can take a while
    // for large pack files. Running it directly on this async task would
    // block the Tokio worker thread and starve every other request
    // scheduled on it, so it's offloaded to the blocking thread pool.
    let packed_file: PathBuf = packed_file.to_path_buf();
    let root_registry: PathBuf = root_registry.to_path_buf();
    tokio::task::spawn_blocking(move || unpack_blocking(&packed_file, &root_registry)).await??;

    info!("The unpacking finished");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;

    /// Builds a small in-memory tar archive with a single file, writes it
    /// to disk, and asserts `unpack()` (now routed through
    /// `tokio::task::spawn_blocking`) still extracts it correctly.
    #[tokio::test]
    async fn unpack_extracts_file_via_spawn_blocking() {
        let src_dir = TempDir::new().unwrap();
        let dest_dir = TempDir::new().unwrap();

        let file_path = src_dir.path().join("hello.txt");
        {
            let mut f = File::create(&file_path).unwrap();
            f.write_all(b"hello from unpack test").unwrap();
        }

        let pack_file_path = src_dir.path().join("pack.tar");
        {
            let tar_file = File::create(&pack_file_path).unwrap();
            let mut builder = tar::Builder::new(tar_file);
            builder
                .append_path_with_name(&file_path, "dist/hello.txt")
                .unwrap();
            builder.finish().unwrap();
        }

        unpack(&pack_file_path, dest_dir.path())
            .await
            .expect("unpack should succeed");

        let extracted = dest_dir.path().join("dist/hello.txt");
        assert!(extracted.exists(), "expected extracted file to exist");
        let contents = fs::read_to_string(extracted).unwrap();
        assert_eq!(contents, "hello from unpack test");
    }

    // ---- Regression tests for issue #5 ----

    const X86: &str = "dist/2023-06-01/cargo-1.70.0-x86_64-unknown-linux-gnu.tar.xz";
    const ARM: &str = "dist/2023-06-01/cargo-1.70.0-aarch64-unknown-linux-gnu.tar.xz";
    const SRC: &str = "dist/2023-06-01/rust-src-1.70.0.tar.xz";
    const MANIFEST: &str = "dist/channel-rust-1.70.0.toml";
    const HISTORY: &str = "mirror-1.70.0-history.toml";

    fn history_for(files: &[&str]) -> String {
        let list = files
            .iter()
            .map(|f| format!("\"{f}\""))
            .collect::<Vec<_>>()
            .join(", ");
        format!("[versions]\n\"2023-06-01\" = [{list}]\n")
    }

    /// Build a pack tar the way `pack()` does (`append_dir_all(".", ..)`).
    fn make_pack(work: &Path, name: &str, files: &[(&str, String)]) -> PathBuf {
        let src = work.join(format!("{name}-src"));
        for (rel, content) in files {
            let p = src.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, content).unwrap();
        }
        let pack = work.join(format!("{name}.tar"));
        let mut builder = tar::Builder::new(File::create(&pack).unwrap());
        builder.append_dir_all(".", &src).unwrap();
        builder.finish().unwrap();
        pack
    }

    /// Pack for rust 1.70.0 / x86_64: what `pack --rust-versions 1.70.0
    /// --platforms x86_64-unknown-linux-gnu` produces, in miniature.
    fn x86_pack(work: &Path) -> PathBuf {
        make_pack(
            work,
            "x86",
            &[
                (X86, "x86 cargo".into()),
                (SRC, "rust-src".into()),
                (MANIFEST, "manifest 1.70.0".into()),
                (HISTORY, history_for(&[X86, SRC])),
            ],
        )
    }

    /// Same version, a different platform (the scenario from issue #5).
    fn arm_pack(work: &Path) -> PathBuf {
        make_pack(
            work,
            "arm",
            &[
                (ARM, "arm cargo".into()),
                (SRC, "rust-src".into()),
                (MANIFEST, "manifest 1.70.0".into()),
                (HISTORY, history_for(&[ARM, SRC])),
            ],
        )
    }

    fn history_files(root: &Path) -> Vec<String> {
        let h: ChannelHistoryFile =
            toml::from_str(&fs::read_to_string(root.join(HISTORY)).unwrap()).unwrap();
        let mut files = h.versions["2023-06-01"].clone();
        files.sort();
        files
    }

    /// Snapshot of every file in the registry (excluding nothing) so tests
    /// can assert a rejected unpack changed nothing at all.
    fn snapshot(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files = Vec::new();
        staged_files(root, root, &mut files).unwrap();
        files.sort();
        files
            .into_iter()
            .map(|rel| {
                let bytes = fs::read(root.join(&rel)).unwrap();
                (rel, bytes)
            })
            .collect()
    }

    #[tokio::test]
    async fn unpacking_new_platform_keeps_existing_platforms() {
        let work = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        unpack(&x86_pack(work.path()), root.path()).await.unwrap();
        unpack(&arm_pack(work.path()), root.path()).await.unwrap();

        // History lists both platforms (before the fix, only aarch64 remained).
        let mut expected = vec![ARM.to_string(), SRC.to_string(), X86.to_string()];
        expected.sort();
        assert_eq!(history_files(root.path()), expected);

        // The earlier version files are byte-for-byte unchanged.
        assert_eq!(
            fs::read_to_string(root.path().join(X86)).unwrap(),
            "x86 cargo"
        );
        assert_eq!(
            fs::read_to_string(root.path().join(ARM)).unwrap(),
            "arm cargo"
        );
        assert_eq!(
            fs::read_to_string(root.path().join(SRC)).unwrap(),
            "rust-src"
        );

        // No staging directories are left behind in the registry root.
        let leftovers: Vec<_> = fs::read_dir(root.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".unpack-staging-")
            })
            .collect();
        assert!(leftovers.is_empty());
    }

    #[tokio::test]
    async fn unpacking_new_version_leaves_older_version_untouched() {
        let work = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        unpack(&x86_pack(work.path()), root.path()).await.unwrap();
        let before = snapshot(root.path());

        let newer = "dist/2023-07-13/cargo-1.71.0-x86_64-unknown-linux-gnu.tar.xz";
        let pack = make_pack(
            work.path(),
            "v171",
            &[
                (newer, "x86 cargo 1.71".into()),
                (
                    "mirror-1.71.0-history.toml",
                    format!("[versions]\n\"2023-07-13\" = [\"{newer}\"]\n"),
                ),
            ],
        );
        unpack(&pack, root.path()).await.unwrap();

        // Every file that existed before is still there with the same bytes.
        let after: HashMap<_, _> = snapshot(root.path()).into_iter().collect();
        for (rel, bytes) in before {
            assert_eq!(after.get(&rel), Some(&bytes), "{} changed", rel.display());
        }
        assert_eq!(
            fs::read_to_string(root.path().join(newer)).unwrap(),
            "x86 cargo 1.71"
        );
    }

    #[tokio::test]
    async fn republishing_same_pack_is_rejected() {
        let work = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let pack = x86_pack(work.path());
        unpack(&pack, root.path()).await.unwrap();
        let before = snapshot(root.path());

        let err = unpack(&pack, root.path()).await.unwrap_err();
        assert!(err.downcast_ref::<AlreadyPublished>().is_some(), "{err:?}");
        assert!(err.to_string().contains("already exist"), "{err}");
        assert_eq!(snapshot(root.path()), before);
    }

    #[tokio::test]
    async fn changing_an_existing_version_file_is_rejected_and_writes_nothing() {
        let work = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        unpack(&x86_pack(work.path()), root.path()).await.unwrap();
        let before = snapshot(root.path());

        // Re-publishes the x86 file with different bytes, plus a genuinely
        // new aarch64 file. The whole pack must be rejected: nothing from it,
        // not even the new file, may land in the registry.
        let pack = make_pack(
            work.path(),
            "tampered",
            &[
                (X86, "DIFFERENT x86 cargo".into()),
                (ARM, "arm cargo".into()),
                (HISTORY, history_for(&[X86, ARM])),
            ],
        );
        let err = unpack(&pack, root.path()).await.unwrap_err();
        let conflict = err
            .downcast_ref::<AlreadyExistsConflict>()
            .expect("expected AlreadyExistsConflict");
        assert_eq!(conflict.0, vec![X86.to_string()]);
        assert!(err.to_string().contains("already exist"), "{err}");
        assert_eq!(snapshot(root.path()), before);
    }

    #[tokio::test]
    async fn latest_channel_pointer_files_can_move_forward() {
        let work = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let d1 = "dist/2023-06-01/cargo-1.70.0-x86_64-unknown-linux-gnu.tar.xz";
        let d2 = "dist/2023-07-13/cargo-1.71.0-x86_64-unknown-linux-gnu.tar.xz";
        let stable = "dist/channel-rust-stable.toml";
        let pack1 = make_pack(
            work.path(),
            "s1",
            &[
                (d1, "1.70".into()),
                (stable, "stable -> 1.70".into()),
                (
                    "mirror-stable-history.toml",
                    format!("[versions]\n\"2023-06-01\" = [\"{d1}\"]\n"),
                ),
            ],
        );
        let pack2 = make_pack(
            work.path(),
            "s2",
            &[
                (d2, "1.71".into()),
                (stable, "stable -> 1.71".into()),
                (
                    "mirror-stable-history.toml",
                    format!("[versions]\n\"2023-07-13\" = [\"{d2}\"]\n"),
                ),
            ],
        );
        unpack(&pack1, root.path()).await.unwrap();
        unpack(&pack2, root.path()).await.unwrap();

        assert_eq!(
            fs::read_to_string(root.path().join(stable)).unwrap(),
            "stable -> 1.71"
        );
        assert_eq!(fs::read_to_string(root.path().join(d1)).unwrap(), "1.70");
        let h: ChannelHistoryFile = toml::from_str(
            &fs::read_to_string(root.path().join("mirror-stable-history.toml")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            h.versions.len(),
            2,
            "both stable dates must stay in history"
        );
    }

    #[test]
    fn pointer_and_history_classification() {
        assert!(is_pointer_file(Path::new("dist/channel-rust-stable.toml")));
        assert!(is_pointer_file(Path::new(
            "dist/channel-rust-1.72.toml.sha256"
        )));
        assert!(is_pointer_file(Path::new("dist/channel-rust-nightly.toml")));
        assert!(!is_pointer_file(Path::new("dist/channel-rust-1.70.0.toml")));
        assert!(!is_pointer_file(Path::new(
            "dist/channel-rust-1.70.0.toml.sha256"
        )));
        assert!(is_pointer_file(Path::new("rustup/release-stable.toml")));
        assert!(is_pointer_file(Path::new(
            "rustup/dist/x86_64-unknown-linux-gnu/rustup-init"
        )));
        assert!(!is_pointer_file(Path::new(X86)));
        assert!(!is_pointer_file(Path::new(
            "dist/2023-06-01/channel-rust-nightly.toml"
        )));
        assert!(!is_pointer_file(Path::new(
            "rustup/archive/1.26.0/x86_64-unknown-linux-gnu/rustup-init"
        )));
        assert!(is_history_file(Path::new(HISTORY)));
        assert!(!is_history_file(Path::new("dist/mirror-x-history.toml")));
    }

    #[tokio::test]
    async fn changing_a_pinned_version_manifest_is_rejected() {
        let work = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        unpack(&x86_pack(work.path()), root.path()).await.unwrap();
        let before = snapshot(root.path());

        let pack = make_pack(
            work.path(),
            "manifest",
            &[
                (MANIFEST, "a DIFFERENT 1.70.0 manifest".into()),
                (ARM, "arm cargo".into()),
                (HISTORY, history_for(&[ARM])),
            ],
        );
        let err = unpack(&pack, root.path()).await.unwrap_err();
        let conflict = err
            .downcast_ref::<AlreadyExistsConflict>()
            .expect("expected AlreadyExistsConflict");
        assert_eq!(conflict.0, vec![MANIFEST.to_string()]);
        assert_eq!(snapshot(root.path()), before);
    }

    #[tokio::test]
    async fn adding_platform_with_shared_rustup_files_is_accepted() {
        // Real packs also carry rustup-init for the rustup version and the
        // "latest" rustup pointers; a second platform pack shares some.
        let work = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let pack_files = |plat: &str, cargo: &str, cargo_body: &str| -> Vec<(String, String)> {
            vec![
                (
                    "rustup/release-stable.toml".into(),
                    "version = \"1.26.0\"\n".into(),
                ),
                (
                    format!("rustup/archive/1.26.0/{plat}/rustup-init"),
                    format!("init {plat}"),
                ),
                (
                    format!("rustup/dist/{plat}/rustup-init"),
                    format!("init {plat}"),
                ),
                (cargo.into(), cargo_body.into()),
                (SRC.into(), "rust-src".into()),
                (HISTORY.into(), history_for(&[cargo, SRC])),
            ]
        };
        let a = pack_files("x86_64-unknown-linux-gnu", X86, "x86 cargo");
        let b = pack_files("aarch64-unknown-linux-gnu", ARM, "arm cargo");
        for (name, files) in [("a", &a), ("b", &b)] {
            let refs: Vec<(&str, String)> =
                files.iter().map(|(k, c)| (k.as_str(), c.clone())).collect();
            unpack(&make_pack(work.path(), name, &refs), root.path())
                .await
                .unwrap();
        }

        for (rel, content) in a.iter().chain(b.iter()) {
            if rel != HISTORY {
                assert_eq!(&fs::read_to_string(root.path().join(rel)).unwrap(), content);
            }
        }
        assert_eq!(history_files(root.path()).len(), 3);
    }

    #[tokio::test]
    async fn entries_outside_toolchain_areas_are_rejected() {
        let work = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let pack = make_pack(
            work.path(),
            "evil",
            &[(X86, "x86".into()), ("index/fo/ob/foobar", "{}".into())],
        );
        let err = unpack(&pack, root.path()).await.unwrap_err();
        assert!(
            err.to_string().contains("outside of the toolchain areas"),
            "{err}"
        );
        assert!(!root.path().join(X86).exists());
        assert!(!root.path().join("index").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_entries_are_rejected() {
        let work = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let src = work.path().join("sym-src");
        fs::create_dir_all(src.join("dist")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", src.join("dist/link")).unwrap();
        let pack = work.path().join("sym.tar");
        let mut builder = tar::Builder::new(File::create(&pack).unwrap());
        builder.follow_symlinks(false);
        builder.append_dir_all(".", &src).unwrap();
        builder.finish().unwrap();

        let err = unpack(&pack, root.path()).await.unwrap_err();
        assert!(err.to_string().contains("unsupported entry"), "{err}");
        assert!(fs::symlink_metadata(root.path().join("dist/link")).is_err());
    }
}
