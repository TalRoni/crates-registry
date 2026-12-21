use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{anyhow, bail, Context, Result};
use sha2::{Digest, Sha256};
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

/// The pack failed checksum verification: at least one staged file doesn't
/// match its recorded SHA-256 or has no checksum at all (issue #61). Each
/// entry names one bad file and why. Nothing from the pack was unpacked.
#[derive(Debug, Error)]
#[error(
    "pack file failed checksum verification (corrupt or incomplete pack); nothing was \
     unpacked: {}",
    .0.join("; ")
)]
pub struct CorruptPack(pub Vec<String>);

const SHA256_SUFFIX: &str = ".sha256";

fn is_sha256_file(rel: &Path) -> bool {
    rel.to_str().is_some_and(|s| s.ends_with(SHA256_SUFFIX))
}

fn with_suffix(rel: &Path, suffix: &str) -> PathBuf {
    let mut s = rel.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// `dist/channel-rust-<channel>.toml` or `dist/<date>/channel-rust-<channel>.toml`.
fn is_channel_manifest(rel: &Path) -> bool {
    rel.starts_with("dist")
        && rel
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("channel-rust-") && n.ends_with(".toml"))
}

/// Files that legitimately carry no checksum, so a missing one isn't an
/// error (they're still verified if a `.sha256` is present):
///
/// * `rustup/release-stable.toml`: upstream publishes no checksum for it,
///   so `pack` can't ship one;
/// * download leftovers that `pack` may write next to an artifact when a
///   download 404s or fails (`*.notfound`, `*.part`, `*.badsha256`).
///   They aren't served to clients.
fn checksum_optional(rel: &Path) -> bool {
    rel == Path::new("rustup/release-stable.toml")
        || rel.to_str().is_some_and(|s| {
            s.ends_with(".notfound") || s.ends_with(".part") || s.ends_with(".badsha256")
        })
}

/// SHA-256 of a file as lowercase hex, hashed in chunks so multi-GB
/// toolchain archives are never read into memory at once.
fn sha256_file(path: &Path) -> Result<String> {
    let mut reader = BufReader::new(
        File::open(path).with_context(|| format!("failed to open {}", path.display()))?,
    );
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// The hash recorded in a `.sha256` file (`<64 hex digits>  <file name>`,
/// as upstream publishes them), lowercased. `Err` holds a description of
/// why the file is unusable.
fn read_sha256_file(path: &Path) -> std::result::Result<String, String> {
    let mut contents = String::new();
    File::open(path)
        .and_then(|f| f.take(4096).read_to_string(&mut contents))
        .map_err(|e| format!("unreadable checksum file ({e})"))?;
    match contents.split_whitespace().next() {
        Some(hash) if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Ok(hash.to_ascii_lowercase())
        }
        _ => Err("malformed checksum file (expected a 64-digit hex SHA-256)".to_string()),
    }
}

/// Map an upstream download URL from a channel manifest
/// (`https://static.rust-lang.org/dist/2023-06-01/cargo-....tar.xz`) to its
/// path in the registry (`dist/2023-06-01/cargo-....tar.xz`), the same way
/// `pack` lays files out. URLs that would escape the root are ignored.
fn manifest_url_to_rel(url: &str) -> Option<PathBuf> {
    let (_, rest) = url.split_once("://")?;
    let (_, path) = rest.split_once('/')?;
    let rel = PathBuf::from(path);
    let normal = rel
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)));
    (normal && rel.components().next().is_some()).then_some(rel)
}

/// `(registry path, sha256)` for every component tarball a channel manifest
/// lists (`[pkg.<name>.target.<target>]` `url`/`hash` and `xz_url`/`xz_hash`).
/// A manifest that doesn't parse yields nothing, so the tarballs it would
/// have covered are reported as having no checksum.
fn manifest_hashes(contents: &str) -> Vec<(PathBuf, String)> {
    let Ok(manifest) = contents.parse::<toml::Table>() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let Some(pkgs) = manifest.get("pkg").and_then(|p| p.as_table()) else {
        return out;
    };
    for pkg in pkgs.values() {
        let Some(targets) = pkg.get("target").and_then(|t| t.as_table()) else {
            continue;
        };
        for target in targets.values() {
            for (url_key, hash_key) in [("url", "hash"), ("xz_url", "xz_hash")] {
                let url = target.get(url_key).and_then(|v| v.as_str());
                let hash = target.get(hash_key).and_then(|v| v.as_str());
                if let (Some(url), Some(hash)) = (url, hash) {
                    if let Some(rel) = manifest_url_to_rel(url) {
                        out.push((rel, hash.to_ascii_lowercase()));
                    }
                }
            }
        }
    }
    out
}

/// Verify every staged file before anything is moved into the registry
/// (issue #61). Packs cross the air gap on removable media, so truncated or
/// bit-flipped files must be caught here, not later as rustup checksum
/// failures on every client.
///
/// * A file with a sibling `<file>.sha256` must match it.
/// * Channel manifests that passed that check vouch for the component
///   tarballs they list (`pack` ships no `.sha256` for those); a listed
///   file must match the manifest's hash.
/// * Any other file (except history files, `.sha256` files themselves and
///   [`checksum_optional`] ones) has no checksum and is rejected, as is a
///   `.sha256` file whose artifact is missing from the pack.
/// * Every file listed in an incoming `mirror-*-history.toml` must be in
///   the pack or already in `root`, which catches packs truncated at a tar
///   entry boundary (those extract without error).
///
/// All problems are collected so the error names every bad file.
fn verify_checksums(staging: &Path, root: &Path, files: &[PathBuf]) -> Result<()> {
    let staged: HashSet<&Path> = files.iter().map(PathBuf::as_path).collect();
    let artifacts: Vec<&Path> = files
        .iter()
        .map(PathBuf::as_path)
        .filter(|rel| !is_history_file(rel) && !is_sha256_file(rel))
        .collect();
    let mut problems: Vec<(PathBuf, String)> = Vec::new();
    let mut bad: HashSet<PathBuf> = HashSet::new();
    let mut digests: HashMap<PathBuf, String> = HashMap::new();
    // `Err` holds a problem description (the file couldn't be read).
    let mut digest = |rel: &Path| -> std::result::Result<String, String> {
        if let Some(d) = digests.get(rel) {
            return Ok(d.clone());
        }
        let d = sha256_file(&staging.join(rel))
            .map_err(|e| format!("{}: unreadable ({e:#})", rel.display()))?;
        digests.insert(rel.to_path_buf(), d.clone());
        Ok(d)
    };

    for rel in files.iter().filter(|rel| is_sha256_file(rel)) {
        let s = rel.to_str().unwrap_or_default();
        let target = Path::new(&s[..s.len() - SHA256_SUFFIX.len()]);
        if !staged.contains(target) {
            problems.push((
                rel.clone(),
                format!(
                    "{}: checksum file without the file it covers",
                    rel.display()
                ),
            ));
        }
    }

    // 1. Files with a `.sha256` next to them.
    let mut has_sidecar: HashSet<&Path> = HashSet::new();
    let mut verified: Vec<&Path> = Vec::new();
    for &rel in &artifacts {
        let sidecar = with_suffix(rel, SHA256_SUFFIX);
        if !staged.contains(sidecar.as_path()) {
            continue;
        }
        has_sidecar.insert(rel);
        match read_sha256_file(&staging.join(&sidecar)) {
            Err(why) => {
                problems.push((rel.to_path_buf(), format!("{}: {why}", sidecar.display())));
                bad.insert(rel.to_path_buf());
            }
            Ok(expected) => {
                let actual = match digest(rel) {
                    Ok(d) => d,
                    Err(why) => {
                        problems.push((rel.to_path_buf(), why));
                        bad.insert(rel.to_path_buf());
                        continue;
                    }
                };
                if actual == expected {
                    verified.push(rel);
                } else {
                    problems.push((
                        rel.to_path_buf(),
                        format!(
                            "{}: SHA-256 mismatch (expected {expected} from {}, got {actual})",
                            rel.display(),
                            sidecar.display()
                        ),
                    ));
                    bad.insert(rel.to_path_buf());
                }
            }
        }
    }

    // 2. Hashes from the channel manifests verified above.
    let mut from_manifests: HashMap<PathBuf, Vec<(String, &Path)>> = HashMap::new();
    for &manifest in verified.iter().filter(|rel| is_channel_manifest(rel)) {
        let contents = fs::read_to_string(staging.join(manifest)).unwrap_or_default();
        for (rel, hash) in manifest_hashes(&contents) {
            from_manifests
                .entry(rel)
                .or_default()
                .push((hash, manifest));
        }
    }

    // 3. Everything is covered by a manifest, a `.sha256`, or neither.
    for &rel in &artifacts {
        if bad.contains(rel) {
            continue;
        }
        if let Some(expected) = from_manifests.get(rel) {
            let actual = match digest(rel) {
                Ok(d) => d,
                Err(why) => {
                    problems.push((rel.to_path_buf(), why));
                    continue;
                }
            };
            if let Some((hash, manifest)) = expected.iter().find(|(h, _)| *h != actual) {
                problems.push((
                    rel.to_path_buf(),
                    format!(
                        "{}: SHA-256 mismatch (expected {hash} from {}, got {actual})",
                        rel.display(),
                        manifest.display()
                    ),
                ));
            }
        } else if !has_sidecar.contains(rel) && !checksum_optional(rel) {
            problems.push((
                rel.to_path_buf(),
                format!(
                    "{}: no checksum (no {SHA256_SUFFIX} file and not listed in a verified \
                     channel manifest in the pack)",
                    rel.display()
                ),
            ));
        }
    }

    // 4. A pack cut off at a tar entry boundary extracts without error but
    //    is missing whole files. Every file a history lists must be in the
    //    pack or already in the registry (a `.notfound` marker means
    //    upstream didn't have it when packing).
    for hist in files.iter().filter(|rel| is_history_file(rel)) {
        let history = match read_history(&staging.join(hist)) {
            Ok(h) => h,
            Err(e) => {
                problems.push((hist.clone(), format!("{}: {e:#}", hist.display())));
                continue;
            }
        };
        let mut listed: Vec<&String> = history.versions.values().flatten().collect();
        listed.sort();
        listed.dedup();
        for entry in listed {
            let rel = Path::new(entry.as_str());
            let normal = rel
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)));
            if !normal || rel.as_os_str().is_empty() {
                problems.push((
                    hist.clone(),
                    format!("{}: invalid path {entry:?}", hist.display()),
                ));
                continue;
            }
            let notfound = with_suffix(rel, ".notfound");
            let present = staged.contains(rel)
                || staged.contains(notfound.as_path())
                || root.join(rel).is_file()
                || root.join(&notfound).is_file();
            if !present {
                problems.push((
                    rel.to_path_buf(),
                    format!(
                        "{entry}: listed in {} but missing from the pack",
                        hist.display()
                    ),
                ));
            }
        }
    }

    if problems.is_empty() {
        return Ok(());
    }
    problems.sort();
    Err(CorruptPack(problems.into_iter().map(|(_, msg)| msg).collect()).into())
}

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
/// * every file is checked against its `.sha256` or the channel manifest
///   that lists it; a corrupt, truncated or unchecksummed file rejects the
///   whole pack with a [`CorruptPack`] error naming every bad file (#61);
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
    if let Some(rel) = files.iter().find(|rel| !is_allowed_pack_path(rel)) {
        bail!(
            "pack file contains {}, outside of the toolchain areas (dist/, rustup/, mirror-*-history.toml)",
            rel.display()
        );
    }
    verify_checksums(staging.path(), root_registry, &files)?;

    // Validate: decide what to do with every file before touching the registry.
    let mut plan = HashMap::new();
    let mut conflicts = Vec::new();
    let mut histories = Vec::new();
    let mut new_version_files = 0usize;
    for rel in files {
        let dest = root_registry.join(&rel);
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

        let sha_path = src_dir.path().join("hello.txt.sha256");
        fs::write(
            &sha_path,
            sha256_line(b"hello from unpack test", "hello.txt"),
        )
        .unwrap();

        let pack_file_path = src_dir.path().join("pack.tar");
        {
            let tar_file = File::create(&pack_file_path).unwrap();
            let mut builder = tar::Builder::new(tar_file);
            builder
                .append_path_with_name(&file_path, "dist/hello.txt")
                .unwrap();
            builder
                .append_path_with_name(&sha_path, "dist/hello.txt.sha256")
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

    /// `<sha256 hex>  <name>`, the format upstream `.sha256` files use.
    fn sha256_line(data: &[u8], name: &str) -> String {
        format!("{:x}  {name}\n", Sha256::digest(data))
    }

    /// Like `make_raw_pack`, but also ships a correct `<file>.sha256` next
    /// to every non-history file, so the pack passes checksum verification.
    fn make_pack(work: &Path, name: &str, files: &[(&str, String)]) -> PathBuf {
        let mut all: Vec<(String, String)> = Vec::new();
        for (rel, content) in files {
            all.push((rel.to_string(), content.clone()));
            if !is_history_file(Path::new(rel)) {
                let file_name = Path::new(rel).file_name().unwrap().to_str().unwrap();
                all.push((
                    format!("{rel}{SHA256_SUFFIX}"),
                    sha256_line(content.as_bytes(), file_name),
                ));
            }
        }
        let refs: Vec<(&str, String)> = all.iter().map(|(k, c)| (k.as_str(), c.clone())).collect();
        make_raw_pack(work, name, &refs)
    }

    /// Build a pack tar the way `pack()` does (`append_dir_all(".", ..)`),
    /// with exactly the given files.
    fn make_raw_pack(work: &Path, name: &str, files: &[(&str, String)]) -> PathBuf {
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
        assert_eq!(conflict.0, vec![X86.to_string(), format!("{X86}.sha256")]);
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
        assert_eq!(
            conflict.0,
            vec![MANIFEST.to_string(), format!("{MANIFEST}.sha256")]
        );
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
    // ---- Regression tests for issue #61 (checksum verification) ----

    fn hex(data: &[u8]) -> String {
        format!("{:x}", Sha256::digest(data))
    }

    /// A channel manifest listing `files` (path, content) as component
    /// tarballs, the way upstream manifests do.
    fn manifest_for(files: &[(&str, &str)]) -> String {
        let mut m = String::from("manifest-version = \"2\"\ndate = \"2023-06-01\"\n");
        for (i, (rel, content)) in files.iter().enumerate() {
            m.push_str(&format!(
                "[pkg.p{i}]\nversion = \"1.70.0\"\n[pkg.p{i}.target.x86_64-unknown-linux-gnu]\n\
                 available = true\nurl = \"https://static.rust-lang.org/{rel}.gz\"\n\
                 hash = \"{}\"\nxz_url = \"https://static.rust-lang.org/{rel}\"\nxz_hash = \"{}\"\n",
                "0".repeat(64),
                hex(content.as_bytes()),
            ));
        }
        m
    }

    /// A pack laid out like a real `pack` run: the pinned manifest and the
    /// rustup-init files carry a `.sha256`, component tarballs don't (the
    /// manifest vouches for them), `release-stable.toml` has no checksum.
    /// `tweak` can corrupt the file list before it is tarred.
    fn realistic_pack(
        work: &Path,
        name: &str,
        tweak: impl FnOnce(&mut Vec<(String, String)>),
    ) -> PathBuf {
        let init = "rustup/archive/1.26.0/x86_64-unknown-linux-gnu/rustup-init";
        let manifest = manifest_for(&[(X86, "x86 cargo"), (SRC, "rust-src")]);
        let mut files: Vec<(String, String)> = vec![
            (X86.into(), "x86 cargo".into()),
            (SRC.into(), "rust-src".into()),
            (
                format!("{MANIFEST}.sha256"),
                sha256_line(manifest.as_bytes(), "channel-rust-1.70.0.toml"),
            ),
            (MANIFEST.into(), manifest),
            (init.into(), "init bytes".into()),
            (
                format!("{init}.sha256"),
                sha256_line(b"init bytes", "rustup-init"),
            ),
            (
                "rustup/release-stable.toml".into(),
                "version = \"1.26.0\"\n".into(),
            ),
            (
                "dist/2023-06-01/rustc-1.70.0-x86_64-unknown-linux-gnu.tar.xz.notfound".into(),
                "Server returned 404".into(),
            ),
            (HISTORY.into(), history_for(&[X86, SRC, MANIFEST])),
        ];
        tweak(&mut files);
        let refs: Vec<(&str, String)> =
            files.iter().map(|(k, c)| (k.as_str(), c.clone())).collect();
        make_raw_pack(work, name, &refs)
    }

    fn set(files: &mut [(String, String)], rel: &str, content: &str) {
        files.iter_mut().find(|(k, _)| k == rel).unwrap().1 = content.into();
    }

    /// Flip one byte (the first) of a file's content.
    fn flip(files: &mut [(String, String)], rel: &str) {
        let entry = files.iter_mut().find(|(k, _)| k == rel).unwrap();
        let mut bytes = entry.1.clone().into_bytes();
        bytes[0] ^= 0x01;
        entry.1 = String::from_utf8(bytes).unwrap();
    }

    fn staging_dirs(root: &Path) -> Vec<String> {
        fs::read_dir(root)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".unpack-staging-"))
            .collect()
    }

    /// Unpack `pack` into a registry that already holds an older version,
    /// expect a `CorruptPack` error, and check the registry (including the
    /// history TOML) is byte-for-byte unchanged and staging was cleaned up.
    async fn assert_rejected_atomically(pack: &Path) -> CorruptPack {
        let work = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let older = "dist/2023-04-20/cargo-1.69.0-x86_64-unknown-linux-gnu.tar.xz";
        let base = make_pack(
            work.path(),
            "base",
            &[
                (older, "1.69".into()),
                (
                    HISTORY,
                    format!("[versions]\n\"2023-04-20\" = [\"{older}\"]\n"),
                ),
            ],
        );
        unpack(&base, root.path()).await.unwrap();
        let before = snapshot(root.path());

        let err = unpack(pack, root.path()).await.unwrap_err();
        let corrupt = err
            .downcast::<CorruptPack>()
            .expect("expected a CorruptPack error");
        assert_eq!(snapshot(root.path()), before, "registry changed");
        assert!(staging_dirs(root.path()).is_empty(), "staging left behind");
        corrupt
    }

    #[tokio::test]
    async fn valid_realistic_pack_unpacks_and_reunpack_is_a_noop() {
        let work = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let pack = realistic_pack(work.path(), "ok", |_| {});
        unpack(&pack, root.path()).await.unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join(X86)).unwrap(),
            "x86 cargo"
        );
        assert!(root.path().join("rustup/release-stable.toml").exists());
        let before = snapshot(root.path());

        let err = unpack(&pack, root.path()).await.unwrap_err();
        assert!(err.downcast_ref::<AlreadyPublished>().is_some(), "{err:?}");
        assert_eq!(snapshot(root.path()), before);
    }

    #[tokio::test]
    async fn flipped_byte_in_manifest_listed_tarball_is_rejected() {
        let work = TempDir::new().unwrap();
        let pack = realistic_pack(work.path(), "flip", |f| flip(f, X86));
        let corrupt = assert_rejected_atomically(&pack).await;
        assert_eq!(corrupt.0.len(), 1, "{corrupt}");
        assert!(corrupt.0[0].starts_with(X86), "{corrupt}");
        assert!(corrupt.0[0].contains("SHA-256 mismatch"), "{corrupt}");
        assert!(corrupt.0[0].contains(MANIFEST), "{corrupt}");
    }

    #[tokio::test]
    async fn flipped_byte_in_file_with_sha256_is_rejected() {
        let work = TempDir::new().unwrap();
        let init = "rustup/archive/1.26.0/x86_64-unknown-linux-gnu/rustup-init";
        let pack = realistic_pack(work.path(), "flip-init", |f| flip(f, init));
        let corrupt = assert_rejected_atomically(&pack).await;
        assert_eq!(corrupt.0.len(), 1, "{corrupt}");
        assert!(corrupt.0[0].starts_with(init), "{corrupt}");
        assert!(
            corrupt.0[0].contains(&format!("{init}.sha256")),
            "{corrupt}"
        );
    }

    #[tokio::test]
    async fn every_bad_file_is_named() {
        let work = TempDir::new().unwrap();
        let init = "rustup/archive/1.26.0/x86_64-unknown-linux-gnu/rustup-init";
        let pack = realistic_pack(work.path(), "multi", |f| {
            flip(f, X86);
            flip(f, SRC);
            set(f, init, "truncated");
        });
        let corrupt = assert_rejected_atomically(&pack).await;
        let msg = corrupt.to_string();
        for bad in [X86, SRC, init] {
            assert!(msg.contains(bad), "{bad} not named in: {msg}");
        }
        assert_eq!(corrupt.0.len(), 3, "{msg}");
    }

    #[tokio::test]
    async fn corrupt_manifest_rejects_it_and_the_tarballs_it_covers() {
        let work = TempDir::new().unwrap();
        let pack = realistic_pack(work.path(), "bad-manifest", |f| flip(f, MANIFEST));
        let corrupt = assert_rejected_atomically(&pack).await;
        let msg = corrupt.to_string();
        assert!(
            corrupt
                .0
                .iter()
                .any(|m| m.starts_with(MANIFEST) && m.contains("mismatch")),
            "{msg}"
        );
        // Without a trustworthy manifest the tarballs have no checksum.
        assert!(msg.contains(&format!("{X86}: no checksum")), "{msg}");
        assert!(msg.contains(&format!("{SRC}: no checksum")), "{msg}");
    }

    #[tokio::test]
    async fn missing_sha256_is_rejected() {
        let work = TempDir::new().unwrap();
        let init = "rustup/archive/1.26.0/x86_64-unknown-linux-gnu/rustup-init";
        let pack = realistic_pack(work.path(), "no-sha", |f| {
            f.retain(|(k, _)| *k != format!("{init}.sha256"));
        });
        let corrupt = assert_rejected_atomically(&pack).await;
        assert_eq!(corrupt.0.len(), 1, "{corrupt}");
        assert!(
            corrupt.0[0].starts_with(&format!("{init}: no checksum")),
            "{corrupt}"
        );
    }

    #[tokio::test]
    async fn tarball_not_listed_in_any_manifest_is_rejected() {
        let work = TempDir::new().unwrap();
        let pack = realistic_pack(work.path(), "unlisted", |f| {
            f.push((ARM.into(), "arm cargo".into()));
        });
        let corrupt = assert_rejected_atomically(&pack).await;
        assert_eq!(corrupt.0.len(), 1, "{corrupt}");
        assert!(
            corrupt.0[0].starts_with(&format!("{ARM}: no checksum")),
            "{corrupt}"
        );
    }

    #[tokio::test]
    async fn malformed_or_orphan_sha256_is_rejected() {
        let work = TempDir::new().unwrap();
        let init = "rustup/archive/1.26.0/x86_64-unknown-linux-gnu/rustup-init";
        let pack = realistic_pack(work.path(), "malformed", |f| {
            set(f, &format!("{init}.sha256"), "not-a-hash  rustup-init\n");
            // `.sha256` whose artifact went missing in transit.
            f.retain(|(k, _)| k != SRC);
            f.push((
                format!("{SRC}.sha256"),
                sha256_line(b"rust-src", "rust-src-1.70.0.tar.xz"),
            ));
        });
        let corrupt = assert_rejected_atomically(&pack).await;
        let msg = corrupt.to_string();
        assert!(
            msg.contains(&format!("{init}.sha256: malformed checksum file")),
            "{msg}"
        );
        assert!(
            msg.contains(&format!(
                "{SRC}.sha256: checksum file without the file it covers"
            )),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn pack_truncated_at_an_entry_boundary_is_rejected() {
        // Both a manifest-covered tarball and a file together with its
        // `.sha256` vanish; only the history still mentions them.
        let work = TempDir::new().unwrap();
        let init = "rustup/archive/1.26.0/x86_64-unknown-linux-gnu/rustup-init";
        let pack = realistic_pack(work.path(), "truncated", |f| {
            f.retain(|(k, _)| k != SRC && !k.starts_with(init));
            let history = history_for(&[X86, SRC, MANIFEST, init]);
            set(f, HISTORY, &history);
        });
        let corrupt = assert_rejected_atomically(&pack).await;
        let msg = corrupt.to_string();
        assert!(
            msg.contains(&format!("{SRC}: listed in {HISTORY} but missing")),
            "{msg}"
        );
        assert!(
            msg.contains(&format!("{init}: listed in {HISTORY} but missing")),
            "{msg}"
        );
        assert_eq!(corrupt.0.len(), 2, "{msg}");
    }

    #[tokio::test]
    async fn history_entry_already_in_registry_or_notfound_is_accepted() {
        let work = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        unpack(&realistic_pack(work.path(), "first", |_| {}), root.path())
            .await
            .unwrap();
        // A later pack for another platform whose history also lists the
        // shared rust-src (already in the registry, not in this pack) and a
        // component upstream 404'd on (only its `.notfound` marker shipped).
        let missing_upstream = "dist/2023-06-01/rustc-1.70.0-x86_64-unknown-linux-gnu.tar.xz";
        let pack = make_pack(
            work.path(),
            "second",
            &[
                (ARM, "arm cargo".into()),
                (HISTORY, history_for(&[ARM, SRC, missing_upstream])),
            ],
        );
        unpack(&pack, root.path()).await.unwrap();
        assert!(root.path().join(ARM).exists());
    }

    #[test]
    fn sha256_file_hashes_in_chunks() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("big");
        // Larger than the 64 KiB read buffer, not a multiple of it.
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        fs::write(&path, &data).unwrap();
        assert_eq!(sha256_file(&path).unwrap(), hex(&data));
    }

    #[test]
    fn manifest_url_mapping() {
        assert_eq!(
            manifest_url_to_rel("https://static.rust-lang.org/dist/2023-06-01/a.tar.xz"),
            Some(PathBuf::from("dist/2023-06-01/a.tar.xz"))
        );
        assert_eq!(
            manifest_url_to_rel("https://static.rust-lang.org/dist/../../etc/passwd"),
            None
        );
        assert_eq!(manifest_url_to_rel("https://static.rust-lang.org/"), None);
        assert_eq!(manifest_url_to_rel("not a url"), None);
    }
}
