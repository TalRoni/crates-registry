use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use sha2::{Digest, Sha256};
use tar::Archive;
use tempfile::TempDir;
use thiserror::Error;
use tracing::{debug, info};

use crate::file_lock;
use crate::{
    cli::PackArgs,
    index::Index,
    pack_crates::{
        collect_crates, is_crates_pack_path, plan_crates, rollback_crates, verify_crates,
        write_crates, PackedCrate, CRATES_PACK_DIR,
    },
    pack_manifest::{build_manifest, verify_manifest, PACK_MANIFEST},
    publish::migrate_legacy_paths,
    rustup::{download_latest, download_pinned_rust_version, ChannelHistoryFile},
};

pub async fn pack(pack_args: PackArgs) -> Result<()> {
    if pack_args.no_toolchains
        && pack_args.crates.is_empty()
        && pack_args.crates_lockfiles.is_empty()
    {
        bail!("--no-toolchains needs crates to pack (--crates-lockfile and/or --crates)");
    }
    let root_registry = TempDir::new()?;
    debug!("Root registry: {}", root_registry.path().display());
    // Resolve and download the crates first: a typo in a crate list or a
    // bad lockfile fails fast instead of after a multi-GB toolchain
    // download.
    let crates = collect_crates(root_registry.path(), &pack_args).await?;
    if crates > 0 {
        info!("Packed {crates} crate version(s)");
    }
    if pack_args.no_toolchains {
        // Crates only.
    } else if !pack_args.rust_versions.is_empty() {
        download_pinned_rust_version(root_registry.path(), &pack_args).await?;
    } else {
        download_latest(root_registry.path(), &pack_args).await?;
    }

    info!(
        "Collect file installations to the pack file: {}",
        pack_args.pack_file.display()
    );

    remove_failed_downloads(root_registry.path())?;
    write_pack(root_registry.path(), &pack_args.pack_file)?;

    info!("The packing finished");
    Ok(())
}

/// Write everything in `dir` to the tar file `pack_file`, followed by the
/// manifest of all files (#107). The manifest must stay the last entry, so
/// that a pack that is cut off anywhere loses it.
fn write_pack(dir: &Path, pack_file: &Path) -> Result<()> {
    let mut files = Vec::new();
    staged_files(dir, dir, &mut files)?;
    let manifest = build_manifest(dir, &files)?;

    let mut tar = tar::Builder::new(File::create(pack_file)?);
    tar.append_dir_all(".", dir)?;
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o644);
    header.set_size(manifest.len() as u64);
    tar.append_data(&mut header, PACK_MANIFEST, manifest.as_slice())?;
    // Not left to `Drop`, which ignores errors.
    tar.into_inner()?;
    Ok(())
}

/// Serializes unpacks within this process, so two concurrent
/// `/api/load-pack-file` uploads can't interleave their plan/commit
/// phases (e.g. both deciding a file is "new" and both moving it in).
/// Extraction and checksum verification run before it is taken. An async
/// mutex, as it is held across the git commit of unpacked crates.
///
/// Unpacks in other processes on the same root (an `unpack` CLI run next to
/// a live server) are serialized by the [`UNPACK_LOCK_FILE`] file lock,
/// taken right after this one (#72).
static UNPACK_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Name of the cross-process unpack lock file in the registry root (#72).
pub(crate) const UNPACK_LOCK_FILE: &str = ".unpack.lock";

/// The registry already has a toolchain file at this path and the pack
/// would change it. Published toolchain versions are immutable (issue #5).
#[derive(Debug, Error)]
#[error(
    "toolchain file(s) already exist in the registry with different content and cannot be \
     overwritten (published versions are immutable): {}",
    .0.join(", ")
)]
pub struct AlreadyExistsConflict(pub Vec<String>);

/// Every toolchain file, history entry and crate version in the pack is
/// already present.
#[derive(Debug, Error)]
#[error(
    "the toolchain version(s) and crate(s) in this pack file already exist in the registry; \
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

/// The pack expands to more than the [`UnpackLimits`] allow (#82). Unlike
/// [`CorruptPack`] the file itself may be fine, so the message names the
/// setting to raise. Nothing from the pack was unpacked.
#[derive(Debug, Error)]
#[error("pack file is too large to unpack; nothing was unpacked: {0}")]
pub struct PackTooLarge(String);

/// Limits on what a pack may expand to (#82). The size of the pack file
/// says little about that: a GNU sparse entry of a few hundred bytes can
/// describe a file of many GiB, all of which would have to be hashed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnpackLimits {
    /// Maximum unpacked size of the whole pack, in bytes
    /// (`--max-unpacked-size`).
    pub max_total_bytes: u64,
    /// Maximum unpacked size of a single entry, in bytes
    /// (`--max-unpacked-entry-size`).
    pub max_entry_bytes: u64,
}

impl UnpackLimits {
    /// Default for [`UnpackLimits::max_total_bytes`] (2 GiB). A current
    /// toolchain for one platform is a bit over 512 MiB, so this fits
    /// stable plus nightly for one platform.
    pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;
    /// Default for [`UnpackLimits::max_entry_bytes`] (512 MiB). The largest
    /// files `pack` downloads, the combined `rust-*.tar.xz` installers, are
    /// about 210 MiB for x86_64 Linux and 320 MiB for the largest platform.
    pub const DEFAULT_MAX_ENTRY_BYTES: u64 = 512 * 1024 * 1024;

    /// Count an entry of `size` bytes towards `total`, the unpacked size of
    /// the pack so far, and fail if that exceeds either limit.
    fn count_entry(&self, total: &mut u64, path: &[u8], size: u64) -> Result<(), PackTooLarge> {
        if size > self.max_entry_bytes {
            return Err(PackTooLarge(format!(
                "{} unpacks to {size} bytes, over the limit of {} bytes per entry \
                 (--max-unpacked-entry-size)",
                String::from_utf8_lossy(path),
                self.max_entry_bytes
            )));
        }
        *total = total.saturating_add(size);
        if *total > self.max_total_bytes {
            return Err(PackTooLarge(format!(
                "its contents unpack to more than the limit of {} bytes in total \
                 (--max-unpacked-size)",
                self.max_total_bytes
            )));
        }
        Ok(())
    }
}

impl Default for UnpackLimits {
    fn default() -> Self {
        Self {
            max_total_bytes: Self::DEFAULT_MAX_TOTAL_BYTES,
            max_entry_bytes: Self::DEFAULT_MAX_ENTRY_BYTES,
        }
    }
}

/// How to unpack a pack file. [`UnpackLimits`] convert into it, with the
/// default for everything else.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UnpackOptions {
    /// What the pack may expand to.
    pub limits: UnpackLimits,
    /// Accept a pack without a manifest (`--allow-missing-manifest`), i.e.
    /// one made by a release from before #107. Files missing from such a
    /// pack may go unnoticed. A manifest that is there is always verified.
    pub allow_missing_manifest: bool,
}

impl From<UnpackLimits> for UnpackOptions {
    fn from(limits: UnpackLimits) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }
}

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
/// error (they're still verified if a `.sha256` is present). Only
/// `rustup/release-stable.toml`: upstream publishes no checksum for it, so
/// `pack` can't ship one.
fn checksum_optional(rel: &Path) -> bool {
    rel == Path::new("rustup/release-stable.toml")
}

/// Suffix of the marker a download leaves when upstream returned 403/404.
const NOTFOUND_SUFFIX: &str = ".notfound";

/// Files that a download may leave next to (or instead of) an artifact:
/// `*.notfound`, `*.part` and `*.badsha256`, and a `.sha256` of one of them
/// (a channel manifest is downloaded as `<manifest>.part` with a
/// `<manifest>.part.sha256`). They are never unpacked into the registry,
/// which would serve them to clients (#89).
fn is_download_leftover(rel: &Path) -> bool {
    rel.to_str().is_some_and(|s| {
        let s = s.strip_suffix(SHA256_SUFFIX).unwrap_or(s);
        [NOTFOUND_SUFFIX, ".part", ".badsha256"]
            .iter()
            .any(|suffix| s.ends_with(suffix))
    })
}

/// The file a `<file>.notfound` marker stands for.
fn notfound_target(rel: &Path) -> Option<PathBuf> {
    rel.to_str()?
        .strip_suffix(NOTFOUND_SUFFIX)
        .map(PathBuf::from)
}

/// Remove the leftovers of failed downloads from the directory about to be
/// packed. `*.notfound` markers stay: they tell `unpack` that a file listed
/// in the history is missing upstream and not from the pack.
fn remove_failed_downloads(dir: &Path) -> Result<()> {
    let mut files = Vec::new();
    staged_files(dir, dir, &mut files)?;
    for rel in files {
        if !is_crates_pack_path(&rel)
            && is_download_leftover(&rel)
            && notfound_target(&rel).is_none()
        {
            fs::remove_file(dir.join(rel))?;
        }
    }
    Ok(())
}

/// Name of the file in the registry root that records which files were
/// missing upstream, according to the `.notfound` markers of the packs
/// unpacked so far (a JSON array of registry paths). The markers themselves
/// aren't unpacked, but a later pack may list the same files in its history
/// without shipping the markers again (#89).
const NOTFOUND_RECORD_FILE: &str = ".unpack-notfound.json";

fn read_notfound_record(root: &Path) -> Result<BTreeSet<PathBuf>> {
    let path = root.join(NOTFOUND_RECORD_FILE);
    match fs::read_to_string(&path) {
        Ok(data) => serde_json::from_str(&data)
            .with_context(|| format!("invalid record of missing files {}", path.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(e) => Err(e).with_context(|| format!("failed to read {}", path.display())),
    }
}

/// SHA-256 of a file as lowercase hex, hashed in chunks so multi-GB
/// toolchain archives are never read into memory at once.
pub(crate) fn sha256_file(path: &Path) -> Result<String> {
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
///   entry boundary (those extract without error). Files in `notfound` are
///   known to be missing upstream and accepted as well. Files that no
///   history lists are only covered by the pack's manifest
///   ([`verify_manifest`]).
///
/// `files` must not contain download leftovers ([`is_download_leftover`]).
/// `digests` holds the SHA-256 of files that were already hashed.
///
/// All problems are collected (as `(path, message)`) so the error names
/// every bad file.
fn checksum_problems(
    staging: &Path,
    root: &Path,
    files: &[PathBuf],
    notfound: &BTreeSet<PathBuf>,
    mut digests: HashMap<PathBuf, String>,
) -> Vec<(PathBuf, String)> {
    let staged: HashSet<&Path> = files.iter().map(PathBuf::as_path).collect();
    let artifacts: Vec<&Path> = files
        .iter()
        .map(PathBuf::as_path)
        .filter(|rel| !is_history_file(rel) && !is_sha256_file(rel))
        .collect();
    let mut problems: Vec<(PathBuf, String)> = Vec::new();
    let mut bad: HashSet<PathBuf> = HashSet::new();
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
    //    pack or already in the registry, unless upstream didn't have it
    //    when packing. Registries unpacked into before #89 hold the
    //    `.notfound` marker for that instead of a record.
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
            let present = staged.contains(rel)
                || notfound.contains(rel)
                || root.join(rel).is_file()
                || root.join(with_suffix(rel, NOTFOUND_SUFFIX)).is_file();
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

    problems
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
/// `crates-pack/` is never copied as-is: its crates are verified and merged
/// into `index/` and `crates/` the way publish writes them (#63).
fn is_allowed_pack_path(rel: &Path) -> bool {
    is_history_file(rel)
        || rel.starts_with("dist")
        || rel.starts_with("rustup")
        || is_crates_pack_path(rel)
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

/// A pack extracted into a staging directory inside the registry root
/// (same filesystem, so moves are single renames) and fully verified.
struct StagedPack {
    staging: TempDir,
    /// Toolchain files (`dist/`, `rustup/`, history files), sorted.
    files: Vec<PathBuf>,
    /// Verified crates from `crates-pack/`.
    crates: Vec<PackedCrate>,
    /// Files the pack has a `.notfound` marker for.
    notfound: BTreeSet<PathBuf>,
}

/// Extract the pack into `staging` entry by entry, enforcing `limits` (#82).
///
/// `Entry::size()` is the number of bytes `tar` is about to write for the
/// entry, not just a header claim: a regular entry is copied up to exactly
/// that size, and for a sparse entry it is the expanded size, holes
/// included, which `tar` has checked against the entry's block map. So
/// sizes are checked before each entry is written, and a pack over a limit
/// is given up on without writing the entry that exceeds it.
///
/// Links are rejected here: `pack` never writes them, and hard links would
/// let one entry be hashed any number of times while being counted once.
fn extract_limited(packed_file: &Path, staging: &Path, limits: UnpackLimits) -> Result<()> {
    // As in `Archive::unpack`: needed for long paths on Windows.
    let staging = &staging.canonicalize()?;
    let mut archive = Archive::new(File::open(packed_file)?);
    let mut total = 0u64;
    let mut directories = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry.context("failed to read the pack file")?;
        let size = entry.size();
        limits.count_entry(&mut total, &entry.path_bytes(), size)?;
        let entry_type = entry.header().entry_type();
        if entry_type.is_symlink() || entry_type.is_hard_link() {
            bail!(
                "pack file contains an unsupported entry (only regular files and directories are allowed): {}",
                String::from_utf8_lossy(&entry.path_bytes())
            );
        }
        // `tar` also treats old-style entries with a trailing slash as
        // directories.
        if entry_type.is_dir()
            || (entry.header().as_ustar().is_none() && entry.path_bytes().ends_with(b"/"))
        {
            directories.push(entry);
        } else {
            entry.unpack_in(staging)?;
        }
    }
    // Like `Archive::unpack`, apply directories last and children first, so
    // that restrictive permissions don't get in the way of their contents.
    directories.sort_by(|a, b| b.path_bytes().cmp(&a.path_bytes()));
    for mut dir in directories {
        if dir.unpack_in(staging)? {
            make_accessible(staging, &dir.path()?)?;
        }
    }
    Ok(())
}

/// Give the owner full access to the staged directory `rel`. With e.g. mode
/// 000 from the pack, neither verification nor the cleanup of the staging
/// directory could get into it, and a rejected pack would stay on disk.
#[cfg(unix)]
fn make_accessible(staging: &Path, rel: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut path = staging.to_path_buf();
    path.extend(
        rel.components()
            .filter(|c| matches!(c, std::path::Component::Normal(_))),
    );
    let mode = fs::symlink_metadata(&path)?.permissions().mode();
    if mode & 0o700 != 0o700 {
        fs::set_permissions(&path, fs::Permissions::from_mode(mode | 0o700))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn make_accessible(_staging: &Path, _rel: &Path) -> Result<()> {
    Ok(())
}

/// Extract `packed_file` and verify it as a whole before anything in the
/// registry is touched (blocking):
///
/// * it may not expand to more than `options.limits` ([`extract_limited`]);
/// * only toolchain areas, `crates-pack/` and the manifest may appear in the
///   pack;
/// * its files must be exactly the ones its manifest lists, with the same
///   hashes ([`verify_manifest`], #107). The manifest is then dropped from
///   staging;
/// * every toolchain file is checked against its `.sha256` or the channel
///   manifest that lists it, and every packed crate against the `cksum`
///   of its index entry; a corrupt, truncated or unchecksummed file
///   rejects the whole pack with a [`CorruptPack`] error naming every bad
///   file (#61, #63);
/// * download leftovers ([`is_download_leftover`]) are dropped from
///   staging, so nothing after this sees them (#89).
fn stage_and_verify(
    packed_file: &Path,
    root_registry: &Path,
    options: UnpackOptions,
) -> Result<StagedPack> {
    fs::create_dir_all(root_registry)?;
    let staging = tempfile::Builder::new()
        .prefix(".unpack-staging-")
        .tempdir_in(root_registry)?;
    extract_limited(packed_file, staging.path(), options.limits)?;

    let mut files = Vec::new();
    staged_files(staging.path(), staging.path(), &mut files)?;
    files.sort();
    let has_manifest = files.iter().any(|rel| rel == Path::new(PACK_MANIFEST));
    files.retain(|rel| rel != Path::new(PACK_MANIFEST));
    if let Some(rel) = files.iter().find(|rel| !is_allowed_pack_path(rel)) {
        bail!(
            "pack file contains {}, outside of the toolchain areas (dist/, rustup/, \
             mirror-*-history.toml) and {CRATES_PACK_DIR}/",
            rel.display()
        );
    }
    let manifest = verify_manifest(staging.path(), &files, options.allow_missing_manifest);
    // `commit_toolchain` only moves planned files out of the staging root, so
    // this is a second safeguard against copying it into the registry.
    if has_manifest {
        fs::remove_file(staging.path().join(PACK_MANIFEST))?;
    }
    let (crate_files, files): (Vec<PathBuf>, Vec<PathBuf>) =
        files.into_iter().partition(|rel| is_crates_pack_path(rel));
    let (leftovers, files): (Vec<PathBuf>, Vec<PathBuf>) =
        files.into_iter().partition(|rel| is_download_leftover(rel));
    let notfound: BTreeSet<PathBuf> = leftovers
        .iter()
        .filter_map(|rel| notfound_target(rel))
        .collect();
    let mut known_notfound = read_notfound_record(root_registry)?;
    known_notfound.extend(notfound.iter().cloned());
    let mut problems = checksum_problems(
        staging.path(),
        root_registry,
        &files,
        &known_notfound,
        manifest.digests,
    );
    let (crates, crate_problems) = verify_crates(staging.path(), &crate_files);
    problems.extend(crate_problems);
    // Report a file once, even if it also differs from the manifest.
    let reported: HashSet<PathBuf> = problems.iter().map(|(rel, _)| rel.clone()).collect();
    problems.extend(
        manifest
            .problems
            .into_iter()
            .filter(|(rel, _)| !reported.contains(rel)),
    );
    if !problems.is_empty() {
        problems.sort();
        return Err(CorruptPack(problems.into_iter().map(|(_, msg)| msg).collect()).into());
    }
    // Removed and not just left out of `files`: `commit_tree` may move a
    // whole staged directory at once. Directories left empty go too: they
    // aren't checked against the registry, as no planned file is in them.
    for rel in &leftovers {
        fs::remove_file(staging.path().join(rel))?;
        for dir in rel.ancestors().skip(1) {
            // Fails if the directory isn't empty.
            if dir.as_os_str().is_empty() || fs::remove_dir(staging.path().join(dir)).is_err() {
                break;
            }
        }
    }
    if !leftovers.is_empty() {
        info!(
            "Skipped {} download leftover(s) in the pack file (*.part, *.notfound, *.badsha256)",
            leftovers.len()
        );
    }
    Ok(StagedPack {
        staging,
        files,
        crates,
        notfound,
    })
}

/// What unpacking the toolchain part of a pack will do.
struct ToolchainPlan {
    plan: HashMap<PathBuf, FileAction>,
    merged_histories: Vec<(PathBuf, String)>,
    /// New contents of [`NOTFOUND_RECORD_FILE`], if it changes.
    notfound_record: Option<String>,
    /// New immutable version files plus new history entries.
    new_items: usize,
}

/// Decide what to do with every staged toolchain file (blocking, touches
/// nothing):
///
/// * a version file that already exists with different content rejects
///   the whole pack with an "already exist" error;
/// * history files are merged, never replaced, so unpacking a new platform
///   for an existing version keeps the platforms unpacked before (issue #5).
fn plan_toolchain(staged: &StagedPack, root_registry: &Path) -> Result<ToolchainPlan> {
    let staging = staged.staging.path();
    let mut plan = HashMap::new();
    let mut conflicts = Vec::new();
    let mut histories = Vec::new();
    let mut new_version_files = 0usize;
    for rel in &staged.files {
        let dest = root_registry.join(rel);
        check_destination(root_registry, rel)?;
        if is_history_file(rel) {
            histories.push(rel);
            continue;
        }
        let action = if !dest.exists() {
            if !is_pointer_file(rel) {
                new_version_files += 1;
            }
            FileAction::New
        } else if files_equal(&staging.join(rel), &dest)? {
            FileAction::Identical
        } else if is_pointer_file(rel) {
            FileAction::ReplacePointer
        } else {
            conflicts.push(rel.display().to_string());
            continue;
        };
        plan.insert(rel.clone(), action);
    }
    if !conflicts.is_empty() {
        return Err(AlreadyExistsConflict(conflicts).into());
    }

    let mut merged_histories = Vec::new();
    let mut new_history_entries = 0usize;
    for rel in histories {
        let incoming = read_history(&staging.join(rel))?;
        let dest = root_registry.join(rel);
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

    let mut record = read_notfound_record(root_registry)?;
    let recorded = record.len();
    record.extend(staged.notfound.iter().cloned());
    let notfound_record = if record.len() > recorded {
        Some(serde_json::to_string_pretty(&record)?)
    } else {
        None
    };
    Ok(ToolchainPlan {
        plan,
        merged_histories,
        notfound_record,
        new_items: new_version_files + new_history_entries,
    })
}

/// Move the planned toolchain files into the registry (blocking). Commits
/// in three passes so readers never see a reference to a file that isn't
/// there yet: (1) immutable version files, (2) "latest" pointer files
/// (sorted, so each manifest's `.sha256` follows it immediately), (3) the
/// record of files missing upstream and the history files. `crates-pack/`
/// is left alone; its crates were merged separately.
fn commit_toolchain(staging: &Path, root_registry: &Path, plan: ToolchainPlan) -> Result<()> {
    let ToolchainPlan {
        plan,
        merged_histories,
        notfound_record,
        ..
    } = plan;
    for entry in fs::read_dir(staging)? {
        let rel = PathBuf::from(entry?.file_name());
        if is_crates_pack_path(&rel) {
            continue;
        }
        commit_tree(staging, &rel, root_registry, &plan)?;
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
        move_file(&staging.join(rel), &dst)?;
    }
    if let Some(contents) = notfound_record {
        write_atomic(&root_registry.join(NOTFOUND_RECORD_FILE), &contents)?;
    }
    for (dest, contents) in merged_histories {
        write_atomic(&dest, &contents)?;
    }
    Ok(())
}

/// Unpack a pack file (toolchains and/or crates) into `root_registry`.
///
/// 1. The pack is extracted and verified as a whole ([`stage_and_verify`]),
///    on the blocking pool so the async executor isn't blocked.
/// 2. Under [`UNPACK_LOCK`] and [`UNPACK_LOCK_FILE`] and, if the pack
///    carries crates, the index publish lock ([`Index::lock_publish`],
///    shared with publish and yank; both also lock across processes),
///    every toolchain file and crate is planned before anything is written:
///    a conflicting toolchain file ([`AlreadyExistsConflict`]) or crate
///    version ([`crate::pack_crates::CrateConflict`]) rejects the pack, and
///    a pack that adds nothing new is rejected with [`AlreadyPublished`].
///    Crate versions already in the registry with the same checksum are
///    skipped.
/// 3. Crates are merged like a publish (#43): `.crate` files, then index
///    files atomically, then one git commit; on failure the crate changes
///    are rolled back. Then the toolchain files are moved in.
///
/// `index` is the server's index when called from `/api/load-pack-file`;
/// the CLI passes `None` and the index at `<root>/index` is opened only if
/// the pack carries crates (toolchain-only packs never touch it).
///
/// The work runs on its own task: if an HTTP client disconnects, warp
/// drops the handler's future, and we must not be cancelled between
/// writing crates and committing (or rolling back) the index.
pub(crate) async fn unpack_with_index(
    packed_file: &Path,
    root_registry: &Path,
    index: Option<Arc<Index>>,
    options: UnpackOptions,
) -> Result<()> {
    crate::critical::spawn(unpack_task(
        packed_file.to_path_buf(),
        root_registry.to_path_buf(),
        index,
        options,
    ))
    .await
    .context("unpack task failed")?
}

async fn unpack_task(
    packed_file: PathBuf,
    root: PathBuf,
    index: Option<Arc<Index>>,
    options: UnpackOptions,
) -> Result<()> {
    let staged = {
        let root = root.clone();
        tokio::task::spawn_blocking(move || stage_and_verify(&packed_file, &root, options))
            .await??
    };

    let _unpack_guard = UNPACK_LOCK.lock().await;
    let _unpack_file_lock =
        file_lock::lock(&root.join(UNPACK_LOCK_FILE), "unpacking into the registry").await?;
    let crates_folder = root.join("crates");
    let index = match (index, staged.crates.is_empty()) {
        (_, true) => None,
        (Some(index), false) => Some(index),
        (None, false) => {
            let index = Index::open_without_config(root.join("index"))
                .await
                .context("failed to open the crate index")?;
            // Like `serve` on startup: move pre-#48 mixed-case files to
            // the lowercase layout the merge below writes to.
            migrate_legacy_paths(&index, &crates_folder)
                .await
                .context("failed to migrate crate paths to lowercase")?;
            Some(Arc::new(index))
        }
    };
    let publish_guard = match &index {
        Some(index) => Some(index.lock_publish().await?),
        None => None,
    };
    let index_root = index.as_ref().map(|i| i.root().to_path_buf());

    let (staged, toolchain_plan, crate_plan) = {
        let root = root.clone();
        let index_root = index_root.clone();
        let crates_folder = crates_folder.clone();
        tokio::task::spawn_blocking(move || -> Result<_> {
            let mut staged = staged;
            let toolchain_plan = plan_toolchain(&staged, &root)?;
            let crates = std::mem::take(&mut staged.crates);
            let crate_plan = match &index_root {
                Some(index_root) => Some(plan_crates(
                    staged.staging.path(),
                    index_root,
                    &crates_folder,
                    crates,
                )?),
                None => None,
            };
            let new_crates = crate_plan.as_ref().map_or(0, |p| p.new_versions());
            if toolchain_plan.new_items == 0 && new_crates == 0 {
                return Err(AlreadyPublished.into());
            }
            if let (Some(plan), Some(index_root)) = (&crate_plan, &index_root) {
                if plan.new_versions() > 0 {
                    write_crates(plan, index_root, &crates_folder)?;
                }
            }
            Ok((staged, toolchain_plan, crate_plan))
        })
        .await??
    };

    if let (Some(index), Some(plan)) = (index.as_ref(), crate_plan) {
        if plan.new_versions() > 0 {
            if let Err(err) = index
                .add_and_commit(plan.meta_paths(), &plan.commit_message())
                .await
            {
                let index_root = index.root().to_path_buf();
                tokio::task::spawn_blocking(move || {
                    rollback_crates(&plan, &index_root, &crates_folder)
                })
                .await?;
                return Err(err.context("failed to commit the unpacked crates to the index"));
            }
            info!(
                "Unpacked {} crate version(s) ({} already present)",
                plan.new_versions(),
                plan.skipped
            );
        } else {
            info!(
                "All {} packed crate version(s) already present",
                plan.skipped
            );
        }
    }
    // The index is done; don't block publishes/yanks while (possibly
    // many GB of) toolchain files are moved in. If that fails, the crates
    // above stay merged; re-unpacking skips them and finishes the rest.
    drop(publish_guard);

    tokio::task::spawn_blocking(move || {
        commit_toolchain(staged.staging.path(), &root, toolchain_plan)
    })
    .await??;
    Ok(())
}

/// [`unpack_with_limits`] with the default [`UnpackOptions`].
pub async fn unpack(packed_file: &Path, root_registry: &Path) -> Result<()> {
    unpack_with_limits(packed_file, root_registry, UnpackOptions::default()).await
}

/// Unpack a pack file into the registry at `root_registry`, rejecting it if
/// it expands to more than the limits in `options` ([`UnpackLimits`] or
/// [`UnpackOptions`]).
pub async fn unpack_with_limits(
    packed_file: &Path,
    root_registry: &Path,
    options: impl Into<UnpackOptions>,
) -> Result<()> {
    let options = options.into();
    info!(
        "Unpacking file installations...\n
        Packed file: {}\n
        Registry: {}",
        packed_file.display(),
        root_registry.display()
    );

    unpack_with_index(packed_file, root_registry, None, options).await?;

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

        fs::create_dir(src_dir.path().join("dist")).unwrap();
        let file_path = src_dir.path().join("dist/hello.txt");
        {
            let mut f = File::create(&file_path).unwrap();
            f.write_all(b"hello from unpack test").unwrap();
        }

        let sha_path = src_dir.path().join("dist/hello.txt.sha256");
        fs::write(
            &sha_path,
            sha256_line(b"hello from unpack test", "hello.txt"),
        )
        .unwrap();

        let work = TempDir::new().unwrap();
        let pack_file_path = work.path().join("pack.tar");
        write_pack(src_dir.path(), &pack_file_path).unwrap();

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

    /// Build a pack tar the way `pack()` does, with exactly the given files
    /// (and the manifest listing them).
    fn make_raw_pack(work: &Path, name: &str, files: &[(&str, String)]) -> PathBuf {
        let src = work.join(format!("{name}-src"));
        for (rel, content) in files {
            let p = src.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, content).unwrap();
        }
        let pack = work.join(format!("{name}.tar"));
        write_pack(&src, &pack).unwrap();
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

    // ---- Regression tests for issue #82 (unpacked size limits) ----

    const MIB: u64 = 1024 * 1024;

    /// Append a GNU sparse entry of `size` bytes that is one big hole
    /// followed by a 512-byte data block.
    fn append_sparse(builder: &mut tar::Builder<File>, path: &str, size: u64) {
        fn octal(field: &mut [u8; 12], value: u64) {
            field.copy_from_slice(format!("{value:011o}\0").as_bytes());
        }
        let mut header = tar::Header::new_gnu();
        header.set_path(path).unwrap();
        header.set_mode(0o644);
        header.set_entry_type(tar::EntryType::GNUSparse);
        header.set_size(512);
        let gnu = header.as_gnu_mut().unwrap();
        octal(&mut gnu.sparse[0].offset, size - 512);
        octal(&mut gnu.sparse[0].numbytes, 512);
        octal(&mut gnu.realsize, size);
        header.set_cksum();
        builder.append(&header, &[b'x'; 512][..]).unwrap();
    }

    fn append_file(builder: &mut tar::Builder<File>, path: &str, data: &[u8]) {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(data.len() as u64);
        builder.append_data(&mut header, path, data).unwrap();
    }

    /// A pack with a sparse file of `size` bytes and its correct checksum.
    fn sparse_pack(work: &Path, size: u64) -> PathBuf {
        let mut hasher = Sha256::new();
        let zeros = vec![0u8; MIB as usize];
        let mut left = size - 512;
        while left > 0 {
            let n = left.min(MIB);
            hasher.update(&zeros[..n as usize]);
            left -= n;
        }
        hasher.update([b'x'; 512]);
        let line = format!("{:x}  sparse.bin\n", hasher.finalize());

        let pack = work.join("sparse.tar");
        let mut builder = tar::Builder::new(File::create(&pack).unwrap());
        append_file(&mut builder, "dist/sparse.bin.sha256", line.as_bytes());
        append_sparse(&mut builder, "dist/sparse.bin", size);
        builder.finish().unwrap();
        pack
    }

    fn limits(max_total_bytes: u64, max_entry_bytes: u64) -> UnpackLimits {
        UnpackLimits {
            max_total_bytes,
            max_entry_bytes,
        }
    }

    /// Unpack `pack` into a registry that already holds a toolchain and a
    /// `.crate`, expect `PackTooLarge`, and check that the registry is
    /// unchanged and staging is gone.
    async fn assert_too_large(pack: &Path, limits: UnpackLimits) -> String {
        let work = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        unpack(&x86_pack(work.path()), root.path()).await.unwrap();
        fs::create_dir_all(root.path().join("crates/st/or")).unwrap();
        fs::write(
            root.path().join("crates/st/or/stored-1.0.0.crate"),
            "stored",
        )
        .unwrap();
        let before = snapshot(root.path());

        let err = unpack_with_limits(pack, root.path(), limits)
            .await
            .unwrap_err();
        let err = err
            .downcast::<PackTooLarge>()
            .expect("expected a PackTooLarge error");
        assert_eq!(snapshot(root.path()), before, "registry changed");
        assert_eq!(staging_dirs(root.path()), Vec::<String>::new());
        err.to_string()
    }

    #[test]
    fn default_unpack_limits() {
        assert_eq!(UnpackLimits::default(), limits(2048 * MIB, 512 * MIB));
    }

    /// The defaults accept real packs, such as the README's `pack` example
    /// (two toolchains, about 827 MiB), and reject the first byte over 2 GiB.
    /// Only the check `extract_limited` makes per entry is run, on sizes.
    #[test]
    fn default_limits_accept_real_pack_sizes() {
        let count = |sizes: &[u64]| {
            let mut total = 0;
            sizes
                .iter()
                .try_for_each(|&s| UnpackLimits::default().count_entry(&mut total, b"dist/f", s))
                .map(|()| total)
                .map_err(|e| e.to_string())
        };

        assert_eq!(count(&[210 * MIB, 210 * MIB, 407 * MIB]), Ok(827 * MIB));
        assert_eq!(count(&[512 * MIB; 4]), Ok(2048 * MIB));
        let err = count(&[512 * MIB, 512 * MIB, 512 * MIB, 512 * MIB, 1]).unwrap_err();
        assert!(err.contains("--max-unpacked-size"), "{err}");
        let err = count(&[512 * MIB + 1]).unwrap_err();
        assert!(err.contains("--max-unpacked-entry-size"), "{err}");
    }

    /// A pack of a few KiB whose sparse entry is otherwise valid (correct
    /// checksum) but expands past the default per-entry limit.
    #[tokio::test]
    async fn tiny_pack_with_huge_sparse_entry_is_rejected_by_default() {
        let work = TempDir::new().unwrap();
        let pack = sparse_pack(work.path(), 513 * MIB);
        assert!(fs::metadata(&pack).unwrap().len() < 8192);
        let err = assert_too_large(&pack, UnpackLimits::default()).await;
        assert!(err.contains("dist/sparse.bin"), "{err}");
        assert!(err.contains("--max-unpacked-entry-size"), "{err}");
    }

    /// Sparse entries are not banned, only counted at their expanded size,
    /// for both limits.
    #[tokio::test]
    async fn sparse_entries_count_at_expanded_size() {
        let work = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let pack = sparse_pack(work.path(), MIB);
        let sidecar = 64 + "  sparse.bin\n".len() as u64;

        let err = assert_too_large(&pack, limits(10 * MIB, MIB - 1)).await;
        assert!(err.contains("--max-unpacked-entry-size"), "{err}");
        let err = assert_too_large(&pack, limits(MIB + sidecar - 1, MIB)).await;
        assert!(err.contains("--max-unpacked-size"), "{err}");

        let options = UnpackOptions {
            limits: limits(MIB + sidecar, MIB),
            allow_missing_manifest: true,
        };
        unpack_with_limits(&pack, root.path(), options)
            .await
            .unwrap();
        let data = fs::read(root.path().join("dist/sparse.bin")).unwrap();
        assert_eq!(data.len() as u64, MIB);
        assert!(data.ends_with(&[b'x'; 512]));
    }

    #[tokio::test]
    async fn oversized_entry_is_rejected() {
        let work = TempDir::new().unwrap();
        let pack = make_pack(work.path(), "big", &[("dist/big.bin", "b".repeat(4097))]);
        let err = assert_too_large(&pack, limits(MIB, 4096)).await;
        assert!(err.contains("dist/big.bin"), "{err}");
        assert!(err.contains("4097 bytes"), "{err}");
    }

    /// Every entry is within the per-entry limit, but not their sum. The
    /// first entries have been staged by the time the limit is hit.
    #[tokio::test]
    async fn cumulative_size_is_limited() {
        let work = TempDir::new().unwrap();
        let pack = work.path().join("many.tar");
        let mut builder = tar::Builder::new(File::create(&pack).unwrap());
        for i in 0..5 {
            append_file(&mut builder, &format!("dist/{i}.bin"), &[b'a'; 1000]);
        }
        // Overwriting an earlier entry doesn't give its bytes back.
        append_file(&mut builder, "dist/0.bin", b"a");
        builder.finish().unwrap();
        let err = assert_too_large(&pack, limits(5000, 1000)).await;
        assert!(err.contains("5000 bytes in total"), "{err}");
    }

    /// A normal pack still unpacks when it is exactly as large as allowed.
    #[tokio::test]
    async fn pack_exactly_at_the_limits_unpacks() {
        let work = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let pack = x86_pack(work.path());
        let sizes: Vec<u64> = Archive::new(File::open(&pack).unwrap())
            .entries()
            .unwrap()
            .map(|e| e.unwrap().size())
            .collect();
        let (total, largest) = (sizes.iter().sum(), *sizes.iter().max().unwrap());

        assert_too_large(&pack, limits(total - 1, largest)).await;
        assert_too_large(&pack, limits(total, largest - 1)).await;
        unpack_with_limits(&pack, root.path(), limits(total, largest))
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join(X86)).unwrap(),
            "x86 cargo"
        );
    }

    /// Hard links would be hashed at full size but occupy no archive bytes.
    #[tokio::test]
    async fn hard_link_entries_are_rejected() {
        let work = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let pack = work.path().join("hardlink.tar");
        let mut builder = tar::Builder::new(File::create(&pack).unwrap());
        append_file(&mut builder, "dist/a", b"data");
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Link);
        header.set_size(0);
        builder
            .append_link(&mut header, "dist/b", "dist/a")
            .unwrap();
        builder.finish().unwrap();

        let err = unpack(&pack, root.path()).await.unwrap_err();
        assert!(err.to_string().contains("unsupported entry"), "{err}");
        assert!(!root.path().join("dist").exists());
        assert_eq!(staging_dirs(root.path()), Vec::<String>::new());
    }

    /// Directory modes from the pack can't keep a rejected pack's staging
    /// directory from being removed.
    #[cfg(unix)]
    #[tokio::test]
    async fn inaccessible_directories_do_not_leave_staging_behind() {
        let work = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let pack = work.path().join("mode.tar");
        let mut builder = tar::Builder::new(File::create(&pack).unwrap());
        for dir in ["dist/", "dist/sub/"] {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_mode(0);
            header.set_size(0);
            builder
                .append_data(&mut header, dir, std::io::empty())
                .unwrap();
        }
        append_file(&mut builder, "dist/sub/no-checksum", b"data");
        builder.finish().unwrap();

        let err = unpack(&pack, root.path()).await.unwrap_err();
        assert_eq!(staging_dirs(root.path()), Vec::<String>::new());
        assert!(err.downcast_ref::<CorruptPack>().is_some(), "{err:#}");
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

    // ---- Regression tests for issue #89 (download leftovers) ----

    const RUSTC: &str = "dist/2023-06-01/rustc-1.70.0-x86_64-unknown-linux-gnu.tar.xz";

    /// Every file under `root` that is a download leftover.
    fn leftovers_in(root: &Path) -> Vec<PathBuf> {
        snapshot(root)
            .into_iter()
            .map(|(rel, _)| rel)
            .filter(|rel| {
                let name = rel.to_str().unwrap().trim_end_matches(".sha256");
                [".part", ".notfound", ".badsha256"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
            })
            .collect()
    }

    /// Leftovers of each kind, next to an artifact, in a directory of their
    /// own and in the pointer area, all with `content`.
    fn push_leftovers(files: &mut Vec<(String, String)>, content: &str) {
        for rel in [
            format!("{X86}.part"),
            format!("{X86}.badsha256"),
            format!("{ARM}.notfound"),
            "dist/2023-07-13/only-leftovers.tar.xz.part".into(),
            "dist/channel-rust-1.71.0.toml.part".into(),
            // Not a valid checksum, which doesn't matter for a leftover.
            "dist/channel-rust-1.71.0.toml.part.sha256".into(),
            "rustup/dist/x86_64-unknown-linux-gnu/rustup-init.part".into(),
        ] {
            files.push((rel, content.into()));
        }
    }

    #[test]
    fn download_leftover_classification() {
        for rel in [
            "dist/a.tar.xz.part",
            "dist/a.tar.xz.notfound",
            "dist/a.tar.xz.badsha256",
            "dist/a.toml.part.sha256",
            "dist/a.toml.part.part",
        ] {
            assert!(is_download_leftover(Path::new(rel)), "{rel}");
        }
        for rel in [X86, MANIFEST, HISTORY, "dist/a.sha256", "dist/x.part/a"] {
            assert!(!is_download_leftover(Path::new(rel)), "{rel}");
        }
    }

    #[tokio::test]
    async fn download_leftovers_are_not_unpacked() {
        let work = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        // Into an empty registry, where whole directories are moved.
        let pack = realistic_pack(work.path(), "a", |f| push_leftovers(f, "one"));
        unpack(&pack, root.path()).await.unwrap();
        assert_eq!(leftovers_in(root.path()), Vec::<PathBuf>::new());
        assert!(root.path().join(X86).is_file());

        // And into an existing one, where files are moved one by one.
        let mut files = vec![
            (HISTORY.to_string(), history_for(&[ARM])),
            (ARM.into(), "arm cargo".into()),
            (format!("{ARM}.sha256"), sha256_line(b"arm cargo", "arm")),
        ];
        push_leftovers(&mut files, "two");
        let refs: Vec<(&str, String)> =
            files.iter().map(|(k, c)| (k.as_str(), c.clone())).collect();
        unpack(&make_raw_pack(work.path(), "b", &refs), root.path())
            .await
            .unwrap();
        assert_eq!(leftovers_in(root.path()), Vec::<PathBuf>::new());
        assert!(root.path().join(ARM).is_file());
    }

    /// Leftovers unpacked before #89 are still in the registry and may
    /// differ from the ones in a later pack.
    #[tokio::test]
    async fn differing_leftover_in_registry_does_not_reject_the_pack() {
        let work = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let mut old = Vec::new();
        push_leftovers(&mut old, "old");
        for (rel, content) in &old {
            let path = root.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }

        let pack = realistic_pack(work.path(), "a", |f| push_leftovers(f, "new"));
        unpack(&pack, root.path()).await.unwrap();
        assert!(root.path().join(X86).is_file());
        for (rel, _) in &old {
            assert_eq!(fs::read_to_string(root.path().join(rel)).unwrap(), "old");
        }
    }

    /// A directory that only held leftovers is dropped with them. It must
    /// not be created, nor fail the commit halfway where the registry has a
    /// file of that name.
    #[tokio::test]
    async fn directories_with_only_leftovers_are_not_unpacked() {
        let work = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("dist")).unwrap();
        fs::write(root.path().join("dist/taken"), "file").unwrap();
        let pack = realistic_pack(work.path(), "a", |f| {
            f.push(("dist/taken/sub/x.part".into(), "x".into()));
            f.push(("dist/2020-01-01/sub/y.notfound".into(), "y".into()));
        });
        unpack(&pack, root.path()).await.unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("dist/taken")).unwrap(),
            "file"
        );
        assert!(!root.path().join("dist/2020-01-01").exists());
        assert!(root.path().join(X86).is_file());
        assert!(root.path().join(HISTORY).is_file());
    }

    /// A history entry whose only trace is a `.notfound` marker is accepted
    /// in the pack with the marker and in later ones without it, but an
    /// entry that never had a marker is still reported as missing.
    #[tokio::test]
    async fn notfound_marker_is_remembered_for_later_packs() {
        let work = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let first = realistic_pack(work.path(), "first", |f| {
            set(f, HISTORY, &history_for(&[X86, SRC, MANIFEST, RUSTC]));
        });
        unpack(&first, root.path()).await.unwrap();
        assert_eq!(leftovers_in(root.path()), Vec::<PathBuf>::new());

        let never_seen = "dist/2023-06-01/clippy-1.70.0-x86_64-unknown-linux-gnu.tar.xz";
        let before = snapshot(root.path());
        let truncated = make_pack(
            work.path(),
            "truncated",
            &[
                (ARM, "arm cargo".into()),
                (HISTORY, history_for(&[ARM, RUSTC, never_seen])),
            ],
        );
        let err = unpack(&truncated, root.path()).await.unwrap_err();
        let corrupt = err.downcast::<CorruptPack>().unwrap();
        assert_eq!(corrupt.0.len(), 1, "{corrupt}");
        assert!(corrupt.0[0].starts_with(never_seen), "{corrupt}");
        assert_eq!(snapshot(root.path()), before);

        let later = make_pack(
            work.path(),
            "later",
            &[
                (ARM, "arm cargo".into()),
                (HISTORY, history_for(&[ARM, RUSTC])),
            ],
        );
        unpack(&later, root.path()).await.unwrap();
        assert!(history_files(root.path()).contains(&RUSTC.to_string()));
    }

    /// Registries unpacked into before #89 have the marker itself.
    #[tokio::test]
    async fn notfound_marker_in_registry_is_still_accepted() {
        let work = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let marker = root.path().join(format!("{RUSTC}.notfound"));
        fs::create_dir_all(marker.parent().unwrap()).unwrap();
        fs::write(marker, "Server returned 404").unwrap();
        let pack = make_pack(
            work.path(),
            "a",
            &[
                (ARM, "arm cargo".into()),
                (HISTORY, history_for(&[ARM, RUSTC])),
            ],
        );
        unpack(&pack, root.path()).await.unwrap();
    }

    /// Other leftovers don't stand in for a missing file.
    #[tokio::test]
    async fn part_file_does_not_satisfy_the_history() {
        let work = TempDir::new().unwrap();
        let pack = realistic_pack(work.path(), "a", |f| {
            f.retain(|(k, _)| k != SRC);
            f.push((format!("{SRC}.part"), "rust-".into()));
        });
        let corrupt = assert_rejected_atomically(&pack).await;
        assert_eq!(corrupt.0.len(), 1, "{corrupt}");
        assert!(corrupt.0[0].starts_with(SRC), "{corrupt}");
    }

    #[test]
    fn failed_downloads_are_not_packed() {
        let dir = TempDir::new().unwrap();
        let mut files = vec![(X86.to_string(), "x86 cargo".to_string())];
        push_leftovers(&mut files, "x");
        for (rel, content) in &files {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        remove_failed_downloads(dir.path()).unwrap();
        let left: Vec<PathBuf> = snapshot(dir.path()).into_iter().map(|(p, _)| p).collect();
        assert_eq!(
            left,
            [PathBuf::from(format!("{ARM}.notfound")), PathBuf::from(X86)]
        );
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

    // ---- Issue #107: the pack-level manifest ----

    const INIT: &str = "rustup/dist/x86_64-unknown-linux-gnu/rustup-init";

    /// `(path, content)` of every file entry of a tar, in order.
    fn tar_files(pack: &Path) -> Vec<(String, Vec<u8>)> {
        Archive::new(File::open(pack).unwrap())
            .entries()
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.header().entry_type().is_file())
            .map(|mut e| {
                let path = e.path().unwrap().to_string_lossy().into_owned();
                let mut data = Vec::new();
                e.read_to_end(&mut data).unwrap();
                (path.trim_start_matches("./").to_string(), data)
            })
            .collect()
    }

    /// A tar with exactly `files`, in that order.
    fn write_tar(path: &Path, files: &[(String, Vec<u8>)]) {
        let mut builder = tar::Builder::new(File::create(path).unwrap());
        for (rel, data) in files {
            append_file(&mut builder, rel, data);
        }
        builder.finish().unwrap();
    }

    /// A realistic pack that also has the `rustup/dist` copy of
    /// `rustup-init`, which no history file lists.
    fn pack_with_init(work: &Path, name: &str) -> PathBuf {
        realistic_pack(work, name, |f| {
            f.push((INIT.into(), "init bytes".into()));
            f.push((
                format!("{INIT}.sha256"),
                sha256_line(b"init bytes", "rustup-init"),
            ));
        })
    }

    /// Unpack a pack that lost the files matching `lost`:
    ///
    /// * cut off right before them, so without its manifest. This is
    ///   rejected, but goes through unnoticed with the flag (as it did for
    ///   every pack before #107);
    /// * with its manifest. This is rejected even with the flag, and exactly
    ///   the lost files are named.
    async fn assert_loss_is_detected(lost: impl Fn(&str) -> bool) {
        let work = TempDir::new().unwrap();
        let mut files = tar_files(&pack_with_init(work.path(), "full"));
        let manifest = files.pop().unwrap();
        assert_eq!(manifest.0, PACK_MANIFEST);
        let (gone, mut kept): (Vec<_>, Vec<_>) = files.into_iter().partition(|(rel, _)| lost(rel));
        assert!(!gone.is_empty());
        let allow = UnpackOptions {
            allow_missing_manifest: true,
            ..UnpackOptions::default()
        };

        // The same files with the lost ones last, cut off at their first
        // tar header.
        let pack = work.path().join("cut.tar");
        let mut ordered = kept.clone();
        ordered.extend(gone.iter().cloned());
        ordered.push(manifest.clone());
        write_tar(&pack, &ordered);
        let cut = Archive::new(File::open(&pack).unwrap())
            .entries()
            .unwrap()
            .nth(kept.len())
            .unwrap()
            .unwrap()
            .raw_header_position();
        File::options()
            .write(true)
            .open(&pack)
            .unwrap()
            .set_len(cut)
            .unwrap();
        let corrupt = assert_rejected_atomically(&pack).await;
        assert_eq!(corrupt.0.len(), 1, "{corrupt}");
        assert!(corrupt.0[0].starts_with(PACK_MANIFEST), "{corrupt}");
        assert!(
            corrupt.0[0].contains("--allow-missing-manifest"),
            "{corrupt}"
        );
        let root = TempDir::new().unwrap();
        unpack_with_limits(&pack, root.path(), allow).await.unwrap();

        kept.push(manifest);
        let pack = work.path().join("dropped.tar");
        write_tar(&pack, &kept);
        let corrupt = assert_rejected_atomically(&pack).await;
        let mut gone: Vec<PathBuf> = gone.into_iter().map(|(rel, _)| rel.into()).collect();
        gone.sort();
        let expected: Vec<String> = gone
            .iter()
            .map(|rel| {
                format!(
                    "{}: listed in {PACK_MANIFEST} but missing from the pack",
                    rel.display()
                )
            })
            .collect();
        assert_eq!(corrupt.0, expected);
        let root = TempDir::new().unwrap();
        let err = unpack_with_limits(&pack, root.path(), allow)
            .await
            .unwrap_err();
        assert!(err.downcast_ref::<CorruptPack>().is_some(), "{err:#}");
        assert!(snapshot(root.path()).is_empty());
    }

    #[tokio::test]
    async fn losing_a_history_file_is_detected() {
        assert_loss_is_detected(|rel| rel == HISTORY).await;
    }

    #[tokio::test]
    async fn losing_rustup_init_with_its_sha256_is_detected() {
        assert_loss_is_detected(|rel| rel.starts_with(INIT)).await;
    }

    #[tokio::test]
    async fn losing_release_stable_is_detected() {
        assert_loss_is_detected(|rel| rel == "rustup/release-stable.toml").await;
    }

    /// The last tar entry is the manifest and lists every other file, with
    /// and without crates in the pack. It isn't copied into the registry.
    #[tokio::test]
    async fn manifest_is_the_last_entry_and_stays_out_of_the_registry() {
        let work = TempDir::new().unwrap();
        let toolchain = pack_with_init(work.path(), "toolchain");
        let mixed = realistic_pack(work.path(), "mixed", |f| {
            let index = serde_json::json!({
                "name": "a", "vers": "1.0.0", "deps": [], "cksum": hex(b"crate a"),
                "features": {}, "yanked": false,
            });
            f.push((format!("{CRATES_PACK_DIR}/index/1/a"), index.to_string()));
            f.push((
                format!("{CRATES_PACK_DIR}/crates/1/a-1.0.0.crate"),
                "crate a".into(),
            ));
        });
        for pack in [toolchain, mixed] {
            let mut files = tar_files(&pack);
            let (last, data) = files.pop().unwrap();
            assert_eq!(last, PACK_MANIFEST);
            let manifest: serde_json::Value = serde_json::from_slice(&data).unwrap();
            let expected: serde_json::Map<_, _> = files
                .into_iter()
                .map(|(rel, data)| (rel, hex(&data).into()))
                .collect();
            assert_eq!(manifest["files"], serde_json::Value::Object(expected));

            let root = TempDir::new().unwrap();
            unpack(&pack, root.path()).await.unwrap();
            assert!(root.path().join(X86).is_file());
            assert!(!root.path().join(PACK_MANIFEST).exists());
        }
    }

    /// Files whose content nothing but the manifest vouches for, and files
    /// that aren't in the manifest although their own checksum is fine.
    #[tokio::test]
    async fn changed_and_unlisted_files_are_rejected() {
        let work = TempDir::new().unwrap();
        let mut files = tar_files(&pack_with_init(work.path(), "a"));
        let release = "rustup/release-stable.toml";
        for (rel, data) in &mut files {
            if rel == release {
                data[0] ^= 1;
            }
        }
        files.push((ARM.into(), b"arm cargo".to_vec()));
        files.push((
            format!("{ARM}.sha256"),
            sha256_line(b"arm cargo", "arm").into_bytes(),
        ));
        let pack = work.path().join("changed.tar");
        write_tar(&pack, &files);
        let corrupt = assert_rejected_atomically(&pack).await;
        assert_eq!(corrupt.0.len(), 3, "{corrupt}");
        assert_eq!(
            corrupt.0[0],
            format!("{ARM}: not listed in {PACK_MANIFEST}")
        );
        assert_eq!(
            corrupt.0[1],
            format!("{ARM}.sha256: not listed in {PACK_MANIFEST}")
        );
        assert!(
            corrupt.0[2].starts_with(&format!("{release}: SHA-256 mismatch")),
            "{corrupt}"
        );
    }

    // ---- Issue #63: crates (and their index entries) in packs ----

    mod crates_in_packs {
        use super::*;
        use crate::pack_crates::CrateConflict;
        use crate::publish::test_support::publish_body;
        use crate::publish::{
            crate_file_name, crate_path, index_file_name, publish_crate, PublishQueue,
        };
        use git2::Repository;
        use std::collections::BTreeMap;

        /// An index line for `name`@`vers` whose `.crate` is `data`.
        fn entry_line(name: &str, vers: &str, data: &[u8]) -> String {
            entry_line_with(name, vers, data, serde_json::json!({}))
        }

        fn entry_line_with(
            name: &str,
            vers: &str,
            data: &[u8],
            extra: serde_json::Value,
        ) -> String {
            let mut entry = serde_json::json!({
                "name": name,
                "vers": vers,
                "deps": [],
                "cksum": hex(data),
                "features": {},
                "yanked": false,
                "links": null,
            });
            for (k, v) in extra.as_object().unwrap() {
                entry[k] = v.clone();
            }
            entry.to_string()
        }

        fn index_pack_path(name: &str) -> String {
            format!(
                "{CRATES_PACK_DIR}/index/{}",
                crate_path(name).join(index_file_name(name)).display()
            )
        }

        fn crate_pack_path(name: &str, vers: &str) -> String {
            format!(
                "{CRATES_PACK_DIR}/crates/{}",
                crate_path(name).join(crate_file_name(name, vers)).display()
            )
        }

        /// The `crates-pack/` files `pack` writes for `crates`
        /// (`(name, vers, .crate contents)`).
        fn crate_files(crates: &[(&str, &str, &str)]) -> Vec<(String, String)> {
            let mut index: BTreeMap<String, Vec<String>> = BTreeMap::new();
            let mut files = Vec::new();
            for (name, vers, data) in crates {
                index
                    .entry(index_pack_path(name))
                    .or_default()
                    .push(entry_line(name, vers, data.as_bytes()));
                files.push((crate_pack_path(name, vers), data.to_string()));
            }
            for (path, lines) in index {
                files.push((path, lines.join("\n") + "\n"));
            }
            files
        }

        fn raw_pack(work: &Path, name: &str, files: &[(String, String)]) -> PathBuf {
            let refs: Vec<(&str, String)> =
                files.iter().map(|(k, c)| (k.as_str(), c.clone())).collect();
            make_raw_pack(work, name, &refs)
        }

        fn crate_pack(work: &Path, name: &str, crates: &[(&str, &str, &str)]) -> PathBuf {
            raw_pack(work, name, &crate_files(crates))
        }

        fn index_file(root: &Path, name: &str) -> PathBuf {
            root.join("index")
                .join(crate_path(name))
                .join(index_file_name(name))
        }

        fn crate_file(root: &Path, name: &str, vers: &str) -> PathBuf {
            root.join("crates")
                .join(crate_path(name))
                .join(crate_file_name(name, vers))
        }

        /// `(vers, cksum)` of every line of `name`'s index file, in order.
        fn indexed(root: &Path, name: &str) -> Vec<(String, String)> {
            fs::read_to_string(index_file(root, name))
                .unwrap()
                .lines()
                .map(|l| {
                    let v: serde_json::Value = serde_json::from_str(l).unwrap();
                    (
                        v["vers"].as_str().unwrap().to_string(),
                        v["cksum"].as_str().unwrap().to_string(),
                    )
                })
                .collect()
        }

        /// Contents of `name`'s index file in the index' `HEAD` commit.
        fn committed(root: &Path, name: &str) -> Option<String> {
            let repo = Repository::open(root.join("index")).unwrap();
            let tree = repo.head().unwrap().peel_to_tree().unwrap();
            let entry = tree
                .get_path(&crate_path(name).join(index_file_name(name)))
                .ok()?;
            let blob = repo.find_blob(entry.id()).unwrap();
            Some(String::from_utf8(blob.content().to_vec()).unwrap())
        }

        fn index_is_clean(root: &Path) -> bool {
            let repo = Repository::open(root.join("index")).unwrap();
            let mut opts = git2::StatusOptions::new();
            opts.include_untracked(true);
            let clean = repo.statuses(Some(&mut opts)).unwrap().is_empty();
            clean
        }

        /// Snapshot of the registry without `index/.git` (whose internals
        /// libgit2 may touch on open).
        fn tree_snapshot(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
            snapshot(root)
                .into_iter()
                .filter(|(rel, _)| !rel.starts_with("index/.git"))
                .collect()
        }

        #[tokio::test]
        async fn crates_unpack_into_a_fresh_registry() {
            let work = TempDir::new().unwrap();
            let root = TempDir::new().unwrap();
            let pack = crate_pack(
                work.path(),
                "c",
                &[
                    ("serde", "1.0.0", "serde 1.0.0"),
                    ("serde", "1.0.1", "serde 1.0.1"),
                    ("Inflector", "0.11.4", "inflector"),
                    ("a", "0.1.0", "one-letter"),
                ],
            );
            unpack(&pack, root.path()).await.unwrap();

            assert_eq!(
                fs::read_to_string(crate_file(root.path(), "serde", "1.0.1")).unwrap(),
                "serde 1.0.1"
            );
            assert_eq!(
                indexed(root.path(), "serde"),
                vec![
                    ("1.0.0".into(), hex(b"serde 1.0.0")),
                    ("1.0.1".into(), hex(b"serde 1.0.1"))
                ]
            );
            // Lowercase layout, like publish (#48).
            assert!(root.path().join("index/in/fl/inflector").is_file());
            assert!(root
                .path()
                .join("crates/in/fl/inflector-0.11.4.crate")
                .is_file());
            assert!(root.path().join("index/1/a").is_file());
            // Committed to git, nothing left over.
            assert!(committed(root.path(), "serde").is_some());
            assert!(committed(root.path(), "Inflector").is_some());
            assert!(index_is_clean(root.path()));
            assert!(!root.path().join(CRATES_PACK_DIR).exists());
            assert!(staging_dirs(root.path()).is_empty());
            // The CLI doesn't know the public URL; `serve` writes config.json.
            assert!(!root.path().join("index/config.json").exists());
        }

        #[tokio::test]
        async fn reunpacking_is_idempotent() {
            let work = TempDir::new().unwrap();
            let root = TempDir::new().unwrap();
            let pack = crate_pack(work.path(), "c", &[("serde", "1.0.0", "serde")]);
            unpack(&pack, root.path()).await.unwrap();
            let before = tree_snapshot(root.path());
            let head = Repository::open(root.path().join("index"))
                .unwrap()
                .head()
                .unwrap()
                .target();

            let err = unpack(&pack, root.path()).await.unwrap_err();
            assert!(err.downcast_ref::<AlreadyPublished>().is_some(), "{err:?}");
            assert_eq!(tree_snapshot(root.path()), before);
            let head_after = Repository::open(root.path().join("index"))
                .unwrap()
                .head()
                .unwrap()
                .target();
            assert_eq!(head, head_after, "no new commit");
            assert_eq!(indexed(root.path(), "serde").len(), 1);
        }

        #[tokio::test]
        async fn existing_versions_are_skipped_and_new_ones_added() {
            let work = TempDir::new().unwrap();
            let root = TempDir::new().unwrap();
            unpack(
                &crate_pack(work.path(), "a", &[("serde", "1.0.0", "serde 1.0.0")]),
                root.path(),
            )
            .await
            .unwrap();
            let first_index = fs::read_to_string(index_file(root.path(), "serde")).unwrap();

            let pack = crate_pack(
                work.path(),
                "b",
                &[
                    ("serde", "1.0.0", "serde 1.0.0"),
                    ("serde", "1.1.0", "serde 1.1.0"),
                ],
            );
            unpack(&pack, root.path()).await.unwrap();
            assert_eq!(
                indexed(root.path(), "serde"),
                vec![
                    ("1.0.0".into(), hex(b"serde 1.0.0")),
                    ("1.1.0".into(), hex(b"serde 1.1.0"))
                ]
            );
            // The existing line is kept byte-for-byte.
            let now = fs::read_to_string(index_file(root.path(), "serde")).unwrap();
            assert!(now.starts_with(&first_index), "{now}");
            assert_eq!(committed(root.path(), "serde").unwrap(), now);
            assert!(index_is_clean(root.path()));
        }

        #[tokio::test]
        async fn different_checksum_for_existing_version_is_rejected() {
            let work = TempDir::new().unwrap();
            let root = TempDir::new().unwrap();
            unpack(
                &crate_pack(work.path(), "a", &[("serde", "1.0.0", "original")]),
                root.path(),
            )
            .await
            .unwrap();
            let before = tree_snapshot(root.path());

            let pack = crate_pack(
                work.path(),
                "b",
                &[("serde", "1.0.0", "DIFFERENT"), ("serde", "1.1.0", "new")],
            );
            let err = unpack(&pack, root.path()).await.unwrap_err();
            let conflict = err
                .downcast_ref::<CrateConflict>()
                .expect("expected CrateConflict");
            assert_eq!(conflict.0.len(), 1, "{conflict}");
            assert!(conflict.0[0].contains("serde 1.0.0"), "{conflict}");
            assert!(err.to_string().contains("immutable"), "{err}");
            // Not even the new 1.1.0 was added.
            assert_eq!(tree_snapshot(root.path()), before);
        }

        #[tokio::test]
        async fn existing_different_crate_file_is_never_overwritten() {
            let work = TempDir::new().unwrap();
            let root = TempDir::new().unwrap();
            let stray = crate_file(root.path(), "serde", "1.0.0");
            fs::create_dir_all(stray.parent().unwrap()).unwrap();
            fs::write(&stray, "stray").unwrap();
            let pack = crate_pack(work.path(), "a", &[("serde", "1.0.0", "packed")]);
            let err = unpack(&pack, root.path()).await.unwrap_err();
            assert!(err.downcast_ref::<CrateConflict>().is_some(), "{err:?}");
            assert_eq!(fs::read_to_string(&stray).unwrap(), "stray");
            assert!(!index_file(root.path(), "serde").exists());
        }

        #[tokio::test]
        async fn look_alike_crate_name_is_rejected() {
            let work = TempDir::new().unwrap();
            let root = TempDir::new().unwrap();
            unpack(
                &crate_pack(work.path(), "a", &[("foo-bar", "1.0.0", "x")]),
                root.path(),
            )
            .await
            .unwrap();
            let before = tree_snapshot(root.path());
            let err = unpack(
                &crate_pack(work.path(), "b", &[("foo_bar", "1.0.0", "y")]),
                root.path(),
            )
            .await
            .unwrap_err();
            let conflict = err
                .downcast_ref::<CrateConflict>()
                .expect("expected CrateConflict");
            assert!(conflict.0[0].contains("foo-bar"), "{conflict}");
            assert_eq!(tree_snapshot(root.path()), before);
        }

        /// A registry with a published crate and an unpacked toolchain;
        /// `pack` must be rejected as corrupt without changing anything.
        async fn assert_crate_pack_rejected(files: Vec<(String, String)>) -> CorruptPack {
            let work = TempDir::new().unwrap();
            let root = TempDir::new().unwrap();
            unpack(
                &crate_pack(work.path(), "base", &[("base", "1.0.0", "base")]),
                root.path(),
            )
            .await
            .unwrap();
            unpack(&x86_pack(work.path()), root.path()).await.unwrap();
            let before = snapshot(root.path());

            // Also carries a valid new toolchain platform and a valid new
            // crate: neither may land.
            let mut all = files;
            for (rel, content) in [
                (ARM, "arm cargo".to_string()),
                (HISTORY, history_for(&[ARM])),
            ] {
                all.push((rel.to_string(), content.clone()));
                if rel != HISTORY {
                    all.push((
                        format!("{rel}.sha256"),
                        sha256_line(content.as_bytes(), "x"),
                    ));
                }
            }
            let pack = raw_pack(work.path(), "bad", &all);
            let err = unpack(&pack, root.path()).await.unwrap_err();
            let corrupt = err
                .downcast::<CorruptPack>()
                .expect("expected a CorruptPack error");
            assert_eq!(snapshot(root.path()), before, "registry changed");
            assert!(staging_dirs(root.path()).is_empty(), "staging left behind");
            corrupt
        }

        #[tokio::test]
        async fn flipped_byte_in_crate_rejects_the_pack() {
            let mut files = crate_files(&[("good", "1.0.0", "good"), ("serde", "1.0.0", "serde")]);
            let target = crate_pack_path("serde", "1.0.0");
            files.iter_mut().find(|(k, _)| *k == target).unwrap().1 = "serdf".into();
            let corrupt = assert_crate_pack_rejected(files).await;
            assert_eq!(corrupt.0.len(), 1, "{corrupt}");
            assert!(corrupt.0[0].starts_with(&target), "{corrupt}");
            assert!(corrupt.0[0].contains("SHA-256 mismatch"), "{corrupt}");
        }

        #[tokio::test]
        async fn missing_or_unlisted_crate_files_reject_the_pack() {
            let mut files = crate_files(&[("serde", "1.0.0", "serde"), ("libc", "0.2.0", "libc")]);
            let missing = crate_pack_path("serde", "1.0.0");
            files.retain(|(k, _)| *k != missing);
            let unlisted = crate_pack_path("libc", "0.3.0");
            files.push((unlisted.clone(), "libc 0.3".into()));
            let corrupt = assert_crate_pack_rejected(files).await;
            let msg = corrupt.to_string();
            assert!(msg.contains(&format!("{missing}: listed in")), "{msg}");
            assert!(msg.contains(&format!("{unlisted}: no checksum")), "{msg}");
            assert_eq!(corrupt.0.len(), 2, "{msg}");
        }

        #[tokio::test]
        async fn malformed_index_files_reject_the_pack() {
            let mut files = crate_files(&[("serde", "1.0.0", "serde")]);
            // Wrong location for the crate name.
            files.push((
                format!("{CRATES_PACK_DIR}/index/xx/yy/libc"),
                entry_line("libc", "0.2.0", b"libc"),
            ));
            // An entry for another crate inside serde's index file, a
            // traversal attempt and a duplicate version.
            let path = index_pack_path("serde");
            let serde_index = files.iter_mut().find(|(k, _)| *k == path).unwrap();
            serde_index.1.push_str(&entry_line("tokio", "1.0.0", b"t"));
            serde_index.1.push('\n');
            serde_index
                .1
                .push_str(&entry_line("serde", "../../../etc", b"t"));
            serde_index.1.push('\n');
            serde_index
                .1
                .push_str(&entry_line("serde", "1.0.0", b"serde"));
            serde_index.1.push_str("\nnot json\n");
            // Something that isn't index/ or crates/.
            files.push((format!("{CRATES_PACK_DIR}/token.txt"), "x".into()));
            let corrupt = assert_crate_pack_rejected(files).await;
            let msg = corrupt.to_string();
            assert!(
                msg.contains("xx/yy/libc: not a valid crate index path"),
                "{msg}"
            );
            assert!(msg.contains("\"tokio\""), "{msg}");
            assert!(msg.contains("../../../etc"), "{msg}");
            assert!(msg.contains("duplicate version 1.0.0"), "{msg}");
            assert!(msg.contains("invalid index entry"), "{msg}");
            assert!(msg.contains("token.txt: unexpected file"), "{msg}");
            assert_eq!(corrupt.0.len(), 6, "{msg}");
        }

        #[tokio::test]
        async fn toolchain_and_crates_in_one_pack() {
            let work = TempDir::new().unwrap();
            let root = TempDir::new().unwrap();
            let mut files = crate_files(&[("serde", "1.0.0", "serde")]);
            for (rel, content) in [(X86, "x86 cargo"), (SRC, "rust-src")] {
                files.push((rel.into(), content.into()));
                files.push((
                    format!("{rel}.sha256"),
                    sha256_line(content.as_bytes(), "f"),
                ));
            }
            files.push((HISTORY.into(), history_for(&[X86, SRC])));
            unpack(&raw_pack(work.path(), "both", &files), root.path())
                .await
                .unwrap();
            assert_eq!(history_files(root.path()), {
                let mut v = vec![SRC.to_string(), X86.to_string()];
                v.sort();
                v
            });
            assert_eq!(indexed(root.path(), "serde").len(), 1);
            assert!(!root.path().join(CRATES_PACK_DIR).exists());

            // Re-unpacking the same pack adds nothing at all.
            let before = tree_snapshot(root.path());
            let err = unpack(&raw_pack(work.path(), "both2", &files), root.path())
                .await
                .unwrap_err();
            assert!(err.downcast_ref::<AlreadyPublished>().is_some(), "{err:?}");
            assert_eq!(tree_snapshot(root.path()), before);
        }

        #[tokio::test]
        async fn toolchain_only_pack_does_not_touch_the_index() {
            let work = TempDir::new().unwrap();
            let root = TempDir::new().unwrap();
            unpack(&x86_pack(work.path()), root.path()).await.unwrap();
            assert!(!root.path().join("index").exists());
            assert!(!root.path().join("crates").exists());
        }

        #[tokio::test]
        async fn index_entries_are_normalized_like_publish() {
            let work = TempDir::new().unwrap();
            let root = TempDir::new().unwrap();
            let line = entry_line_with(
                "nsfeat",
                "1.0.0",
                b"ns",
                serde_json::json!({
                    "features": {"std": [], "serde": ["dep:serde"]},
                    "rust_version": "1.70",
                    "pubtime": "2024-01-01T00:00:00Z",
                }),
            );
            let files = vec![
                (index_pack_path("nsfeat"), line),
                (crate_pack_path("nsfeat", "1.0.0"), "ns".to_string()),
            ];
            unpack(&raw_pack(work.path(), "ns", &files), root.path())
                .await
                .unwrap();
            let v: serde_json::Value = serde_json::from_str(
                &fs::read_to_string(index_file(root.path(), "nsfeat")).unwrap(),
            )
            .unwrap();
            assert_eq!(v["v"], 2);
            assert_eq!(v["features"], serde_json::json!({"std": []}));
            assert_eq!(v["features2"], serde_json::json!({"serde": ["dep:serde"]}));
            assert_eq!(v["rust_version"], "1.70");
            assert!(v.get("pubtime").is_none());
        }

        /// Publishes and an unpack of the same crate run concurrently
        /// against the server's index; every version must survive and be
        /// committed (they share the index publish lock).
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn concurrent_publish_and_unpack_keep_every_version() {
            let work = TempDir::new().unwrap();
            let root = TempDir::new().unwrap();
            let addr: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
            let index = Arc::new(
                Index::new(root.path().join("index"), &addr.into())
                    .await
                    .unwrap(),
            );
            let crates_folder = root.path().join("crates");

            let packed: Vec<(String, String)> = (0..5)
                .map(|i| (format!("1.0.{i}"), format!("packed {i}")))
                .collect();
            let refs: Vec<(&str, &str, &str)> = packed
                .iter()
                .map(|(v, d)| ("racy", v.as_str(), d.as_str()))
                .collect();
            let pack = crate_pack(work.path(), "racy", &refs);

            let mut tasks = Vec::new();
            for i in 0..5 {
                let index = index.clone();
                let crates_folder = crates_folder.clone();
                tasks.push(tokio::spawn(async move {
                    publish_crate(
                        publish_body("racy", &format!("2.0.{i}"), format!("pub {i}").as_bytes()),
                        index,
                        &crates_folder,
                        &PublishQueue::default(),
                    )
                    .await
                }));
            }
            let unpack_task = {
                let index = index.clone();
                let root = root.path().to_path_buf();
                tokio::spawn(async move {
                    unpack_with_index(&pack, &root, Some(index), UnpackOptions::default()).await
                })
            };
            for task in tasks {
                task.await.unwrap().unwrap();
            }
            unpack_task.await.unwrap().unwrap();

            let mut versions: Vec<String> = indexed(root.path(), "racy")
                .into_iter()
                .map(|(v, _)| v)
                .collect();
            versions.sort();
            let mut expected: Vec<String> = (0..5)
                .flat_map(|i| [format!("1.0.{i}"), format!("2.0.{i}")])
                .collect();
            expected.sort();
            assert_eq!(versions, expected);
            assert_eq!(
                committed(root.path(), "racy").unwrap(),
                fs::read_to_string(index_file(root.path(), "racy")).unwrap()
            );
            assert!(index_is_clean(root.path()));
            for v in &expected {
                assert!(crate_file(root.path(), "racy", v).is_file(), "{v}");
            }
        }

        #[tokio::test]
        async fn failed_commit_rolls_back_unpacked_crates() {
            let work = TempDir::new().unwrap();
            let root = TempDir::new().unwrap();
            unpack(
                &crate_pack(work.path(), "a", &[("serde", "1.0.0", "serde 1.0.0")]),
                root.path(),
            )
            .await
            .unwrap();
            let before = tree_snapshot(root.path());

            // A stale git index lock makes the commit fail.
            let lock = root.path().join("index/.git/index.lock");
            fs::write(&lock, "").unwrap();
            let pack = crate_pack(
                work.path(),
                "b",
                &[
                    ("serde", "1.1.0", "serde 1.1.0"),
                    ("fresh", "0.1.0", "fresh"),
                ],
            );
            let err = unpack(&pack, root.path()).await.unwrap_err();
            assert!(err.to_string().contains("commit"), "{err:#}");
            fs::remove_file(&lock).unwrap();

            assert_eq!(tree_snapshot(root.path()), before);
            assert!(!root.path().join("index/fr").exists());
            assert!(!root.path().join("crates/fr").exists());

            // And it can be retried.
            unpack(&pack, root.path()).await.unwrap();
            assert_eq!(indexed(root.path(), "serde").len(), 2);
            assert!(index_is_clean(root.path()));
        }

        // ---- Cross-process locking (#72) ----

        use crate::file_lock::test_support::hold_lock_in_child_process;
        use crate::index::INDEX_LOCK_FILE;
        use std::time::Duration;

        /// How long a writer must stay blocked while another process
        /// holds the lock.
        const BLOCKED_FOR: Duration = Duration::from_millis(700);
        const FINISH_WITHIN: Duration = Duration::from_secs(30);

        fn index_lock(root: &Path) -> PathBuf {
            root.join("index/.git").join(INDEX_LOCK_FILE)
        }

        /// A CLI unpack of crates waits while another process (e.g. a
        /// server publishing) holds the index lock, and goes through once
        /// it is released.
        #[tokio::test]
        async fn unpack_waits_for_index_lock_held_by_another_process() {
            let work = TempDir::new().unwrap();
            let root = TempDir::new().unwrap();
            unpack(
                &crate_pack(work.path(), "a", &[("serde", "1.0.0", "serde 1.0.0")]),
                root.path(),
            )
            .await
            .unwrap();

            let holder = hold_lock_in_child_process(&index_lock(root.path()));
            let pack = crate_pack(work.path(), "b", &[("serde", "1.1.0", "serde 1.1.0")]);
            let task = {
                let root = root.path().to_path_buf();
                tokio::spawn(async move { unpack(&pack, &root).await })
            };
            tokio::time::sleep(BLOCKED_FOR).await;
            assert!(
                !task.is_finished(),
                "unpack did not wait for the index lock"
            );
            assert_eq!(indexed(root.path(), "serde").len(), 1);

            holder.release();
            tokio::time::timeout(FINISH_WITHIN, task)
                .await
                .expect("unpack still blocked after the lock was released")
                .unwrap()
                .unwrap();
            assert_eq!(indexed(root.path(), "serde").len(), 2);
            assert!(index_is_clean(root.path()));
        }

        /// A toolchain-only unpack waits while another process holds the
        /// registry's unpack lock (e.g. a server running
        /// `/api/load-pack-file`).
        #[tokio::test]
        async fn unpack_waits_for_unpack_lock_held_by_another_process() {
            let work = TempDir::new().unwrap();
            let root = TempDir::new().unwrap();
            let holder = hold_lock_in_child_process(&root.path().join(UNPACK_LOCK_FILE));
            let pack = x86_pack(work.path());
            let task = {
                let root = root.path().to_path_buf();
                tokio::spawn(async move { unpack(&pack, &root).await })
            };
            tokio::time::sleep(BLOCKED_FOR).await;
            assert!(
                !task.is_finished(),
                "unpack did not wait for the unpack lock"
            );
            assert!(!root.path().join(X86).exists());

            holder.release();
            tokio::time::timeout(FINISH_WITHIN, task)
                .await
                .expect("unpack still blocked after the lock was released")
                .unwrap()
                .unwrap();
            assert!(root.path().join(X86).is_file());
        }

        /// A server-side publish waits while another process (e.g. a CLI
        /// unpack) holds the index lock. Yank and `/api/load-pack-file` go
        /// through the same `Index::lock_publish`.
        #[tokio::test]
        async fn publish_waits_for_index_lock_held_by_another_process() {
            let root = TempDir::new().unwrap();
            let addr: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
            let index = Arc::new(
                Index::new(root.path().join("index"), &addr.into())
                    .await
                    .unwrap(),
            );
            let crates_folder = root.path().join("crates");

            let holder = hold_lock_in_child_process(&index_lock(root.path()));
            let task = {
                let index = index.clone();
                let crates_folder = crates_folder.clone();
                tokio::spawn(async move {
                    publish_crate(
                        publish_body("locked", "1.0.0", b"locked"),
                        index,
                        &crates_folder,
                        &PublishQueue::default(),
                    )
                    .await
                })
            };
            tokio::time::sleep(BLOCKED_FOR).await;
            assert!(
                !task.is_finished(),
                "publish did not wait for the index lock"
            );
            assert!(!index_file(root.path(), "locked").exists());

            holder.release();
            tokio::time::timeout(FINISH_WITHIN, task)
                .await
                .expect("publish still blocked after the lock was released")
                .unwrap()
                .unwrap();
            assert_eq!(indexed(root.path(), "locked").len(), 1);
            assert!(index_is_clean(root.path()));
        }
    }
}
