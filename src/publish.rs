use std::cell::Cell;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::convert::TryInto as _;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fmt::Display;
use std::fmt::Formatter;
use std::fmt::Result as FmtResult;
use std::fs::create_dir_all;
use std::fs::File;
use std::io::ErrorKind;
use std::io::Write as _;
use std::mem::size_of;
use std::ops::Deref as _;
use std::path::Path;
use std::path::PathBuf;
use std::slice::from_ref as slice_from_ref;
use std::str::from_utf8 as str_from_utf8;
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use anyhow::ensure;
use anyhow::Context as _;
use anyhow::Result;

use serde_json::to_string;
use sha2::Digest as _;
use sha2::Sha256;

use serde::Deserialize;
use serde::Serialize;
use serde_json::from_slice;

use tokio::sync::Semaphore;

use tracing::warn;

use bytes::Bytes;

use crate::index::Entries;
use crate::index::Entry;
use crate::index::Index;

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Dev,
    Build,
    Normal,
}

impl Display for Kind {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        let s = match self {
            Kind::Dev => "dev",
            Kind::Build => "build",
            Kind::Normal => "normal",
        };
        f.write_str(s)
    }
}

#[derive(Debug, Deserialize)]
struct Dep {
    /// Name of the dependency. If the dependency is renamed from the
    /// original package name, this is the original name. The new package
    /// name is stored in the `explicit_name_in_toml` field.
    name: String,
    /// The semver requirement for this dependency.
    version_req: String,
    /// Array of features (as strings) enabled for this dependency.
    features: Vec<String>,
    /// Boolean of whether or not this is an optional dependency.
    optional: bool,
    /// Boolean of whether or not default features are enabled.
    default_features: bool,
    /// The target platform for the dependency. Null if not a target
    /// dependency. Otherwise, a string such as "cfg(windows)".
    target: Option<String>,
    /// The dependency kind.
    kind: Option<Kind>,
    /// The URL of the index of the registry where this dependency is from
    /// as a string. If not specified or null, it is assumed the
    /// dependency is in the current registry.
    registry: Option<String>,
    /// If the dependency is renamed, this is a string of the new package
    /// name. If not specified or null, this dependency is not renamed.
    explicit_name_in_toml: Option<String>,
}

impl From<Dep> for crate::index::Dep {
    fn from(source: Dep) -> Self {
        let (name, package) = match source.explicit_name_in_toml {
            Some(n) => (n, Some(source.name)),
            None => (source.name, None),
        };
        Self {
            name,
            req: source.version_req,
            features: source.features,
            optional: source.optional,
            default_features: source.default_features,
            target: source.target,
            kind: source.kind.map(|k| k.to_string()),
            registry: source.registry,
            package,
        }
    }
}

#[derive(Debug, Deserialize)]
#[allow(unused)]
struct MetaData {
    /// The name of the package.
    name: String,
    /// The version of the package being published.
    vers: String,
    /// Array of direct dependencies of the package.
    deps: Vec<Dep>,
    /// Set of features defined for the package. Each feature maps to an
    /// array of features or dependencies it enables. Cargo does not
    /// impose limitations on feature names, but crates.io requires
    /// alphanumeric ASCII, '_' or '-' characters.
    features: BTreeMap<String, Vec<String>>,
    /// List of strings of the authors.
    /// May be empty. crates.io requires at least one entry.
    authors: Vec<String>,
    /// Description field from the manifest. May be null. crates.io
    /// requires at least some content.
    description: Option<String>,
    /// String of the URL to the website for this package's documentation.
    /// May be null.
    documentation: Option<String>,
    /// String of the URL to the website for this package's home page. May
    /// be null.
    homepage: Option<String>,
    /// String of the content of the README file. May be null.
    readme: Option<String>,
    /// String of a relative path to a README file in the crate.
    /// May be null.
    readme_file: Option<String>,
    /// Array of strings of keywords for the package.
    keywords: Vec<String>,
    /// Array of strings of categories for the package.
    categories: Vec<String>,
    /// String of the license for the package. May be null. crates.io
    /// requires either `license` or `license_file` to be set.
    license: Option<String>,
    /// String of a relative path to a license file in the crate. May be
    /// null.
    license_file: Option<String>,
    /// String of the URL to the website for the source repository of this
    /// package. May be null.
    repository: Option<String>,
    /// Optional object of "status" badges. Each value is an object of
    /// arbitrary string to string mappings. crates.io has special
    /// interpretation of the format of the badges.
    badges: BTreeMap<String, BTreeMap<String, String>>,
    /// The `links` string value from the package's manifest, or null if
    /// not specified. This field is optional and defaults to null.
    links: Option<String>,
    /// The minimal supported Rust version (`rust-version` from the
    /// manifest). May be null or absent (older cargo does not send it).
    #[serde(default)]
    rust_version: Option<String>,
}

impl From<(MetaData, &[u8])> for Entry {
    fn from(source: (MetaData, &[u8])) -> Self {
        let (metadata, data) = source;
        // Features using `dep:` / `pkg?/feat` syntax go into `features2`
        // (with `v: 2`) so that older cargo ignores rather than chokes on
        // them; see the cargo registry index format.
        let (features, features2) = Entry::split_features(metadata.features);
        let v = features2.as_ref().map(|_| Entry::FEATURES2_SCHEMA_VERSION);

        Self {
            name: metadata.name,
            vers: metadata.vers,
            deps: metadata
                .deps
                .into_iter()
                .map(crate::index::Dep::from)
                .collect(),
            cksum: format!("{:x}", Sha256::digest(data)),
            features,
            yanked: false,
            links: metadata.links,
            features2,
            v,
            rust_version: metadata
                .rust_version
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty()),
        }
    }
}

/// Craft the file name for a crate named `name` in version `version`.
///
/// Like the index, `.crate` storage is keyed on the lowercased crate
/// name (see [`crate_path`] and issue #48).
pub fn crate_file_name(name: &str, version: &str) -> String {
    format!("{}-{}.crate", name.to_ascii_lowercase(), version)
}

/// The file name of a crate's index file. The cargo index format
/// requires this to be the lowercased crate name (see issue #48).
pub fn index_file_name(name: &str) -> String {
    name.to_ascii_lowercase()
}

/// Normalize a crate name for uniqueness checks: names that only differ
/// in ASCII case or in `-` vs `_` denote the same crate (as on
/// crates.io, and as cargo treats them in lookups; see issue #48).
pub(crate) fn normalized_crate_name(name: &str) -> String {
    name.bytes()
        .map(|b| match b {
            b'-' => '_',
            b => b.to_ascii_lowercase() as char,
        })
        .collect()
}

/// Maximum length we allow for a crate name. This matches crates.io's
/// own limit and, combined with the charset restriction below, also
/// bounds how large a single path component derived from a name can
/// get (a minor DoS/resource-abuse mitigation; see issue #27 review).
const MAX_CRATE_NAME_LEN: usize = 64;

/// Maximum length we allow for a crate version string. Real semver
/// versions are short; this is a generous upper bound that still
/// prevents unbounded path components.
const MAX_CRATE_VERSION_LEN: usize = 128;

/// Check whether `name` is a valid crate name that is safe to use for
/// constructing file system paths.
///
/// This restricts crate names to a known-safe charset (ASCII
/// alphanumerics, `-`, and `_`), rejects empty strings, and caps the
/// length. In particular, this rejects any path separators (`/`, `\`)
/// as well as `.` (and so also `..`), preventing path traversal attacks
/// via a crafted crate name (see issue #27).
///
/// This is intentionally narrower in scope than full crates.io name
/// validation (e.g. it allows `_`-only or digit-leading names): the
/// goal here is solely to make the name safe to embed in a file system
/// path, not to fully replicate crates.io's naming rules.
///
/// This helper is shared between the publish path (`publish.rs`) and
/// the download path (`serve.rs`) so both stay in sync; see issue #27
/// review for why this must not be publish-only.
pub(crate) fn is_valid_crate_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_CRATE_NAME_LEN
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Check whether `version` is a valid crate version that is safe to use
/// for constructing file system paths.
///
/// This restricts crate versions to a known-safe charset (ASCII
/// alphanumerics, `-`, `_`, `.`, and `+`, which covers valid semver
/// strings including pre-release/build metadata), caps the length, and
/// still rejects path separators (`/`, `\`) and any `..` path traversal
/// sequence (see issue #27).
///
/// As with [`is_valid_crate_name`], this is intentionally
/// traversal-focused rather than a full semver validator (e.g. it
/// doesn't enforce semver shape), and is shared between `publish.rs`
/// and `serve.rs`.
pub(crate) fn is_valid_crate_version(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= MAX_CRATE_VERSION_LEN
        && !version.contains("..")
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+'))
}

/// Extract and parse a `u32` value from a `Bytes` object.
fn parse_u32(bytes: &mut Bytes) -> Result<u32> {
    ensure!(bytes.len() >= size_of::<u32>(), "not enough data for u32");

    let value = bytes.split_to(size_of::<u32>());
    // The cargo publish wire format encodes both lengths as 32-bit
    // *little-endian* integers, independent of the host's byte order
    // (see issue #65).
    let value = u32::from_le_bytes(value.deref().try_into().unwrap());
    Ok(value)
}

/// Upper bound on the total number of bytes we are willing to
/// decompress when validating an uploaded `.crate`. This matches the
/// unpack limit cargo and crates.io apply (512 MiB) and protects
/// against decompression bombs: the 20 MiB request body cap alone does
/// not bound the decompressed size (see issue #65).
const MAX_CRATE_UNPACKED_SIZE: u64 = 512 * 1024 * 1024;

/// Upper bound on the size of a crate's `Cargo.toml`, which (unlike the
/// rest of the archive) is read into memory to be parsed. Parsing can take
/// about 500 times the manifest's size in memory (many short dotted keys).
/// Real manifests are far smaller, except for some 2023 releases of icon
/// crates with a feature per icon: up to 490 KiB for `yew_icons`, but 1.5 MB
/// for `icondata`, which is refused (see issue #120).
const MAX_CRATE_MANIFEST_SIZE: u64 = 512 * 1024;

/// Upper bound on the number of bytes read to get from the end of one
/// entry's contents to the start of the next one's. Besides the headers,
/// that is the entry's GNU long name, GNU long link and local pax data,
/// which `tar` reads into memory before handing out the entry (see issue
/// #92). Paths are at most a few KiB long, so this is plenty.
const MAX_ENTRY_METADATA_SIZE: u64 = 64 * 1024;

/// Validating a crate takes CPU time and memory (parsing a large
/// `Cargo.toml` can take many times its size), so only this many
/// validations run at a time; further publishes wait (see issue #92).
const MAX_CONCURRENT_VALIDATIONS: usize = 4;

/// Each publish holds its request body (up to 20 MiB, see also
/// [`BodyLimiter`](crate::publish_body::BodyLimiter)), and its parsed
/// metadata once its validation has started, until it is stored. So only
/// this many are admitted at a time, whether they are being validated, are
/// being stored or wait for either (see issue #120).
pub(crate) const MAX_PENDING_PUBLISHES: usize = 16;

/// How long a publish may wait for its validation to start.
const MAX_VALIDATION_WAIT: Duration = Duration::from_secs(30);

/// Limits the publishes a server works on at a time.
pub(crate) struct PublishQueue {
    /// One permit per admitted publish.
    slots: Arc<Semaphore>,
    /// One permit per running validation.
    validations: Arc<Semaphore>,
    max_wait: Duration,
}

impl Default for PublishQueue {
    fn default() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(MAX_PENDING_PUBLISHES)),
            validations: Arc::new(Semaphore::new(MAX_CONCURRENT_VALIDATIONS)),
            max_wait: MAX_VALIDATION_WAIT,
        }
    }
}

/// The publish was refused, with nothing written, because the server is
/// working on too many others.
///
/// Mapped to `503 Service Unavailable` with `Retry-After` (and a
/// cargo-format JSON error body) by the server's rejection handler.
#[derive(Debug)]
pub(crate) struct Busy(pub(crate) &'static str);

impl Busy {
    /// Value of the `Retry-After` header, in seconds.
    pub(crate) const RETRY_AFTER_SECS: u64 = 5;
}

impl Display for Busy {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str(self.0)
    }
}

impl std::error::Error for Busy {}

/// A `Read` adapter failing once more than `remaining` bytes have been
/// read through it, or more than `metadata_budget` bytes since that was
/// last set (`None`: no such limit).
struct LimitedReader<'a, R> {
    inner: R,
    remaining: u64,
    metadata_budget: &'a Cell<Option<u64>>,
}

impl<R: std::io::Read> std::io::Read for LimitedReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        // Allow reading one byte past the limit so that "exactly at the
        // limit" and "over the limit" can be told apart.
        let max = buf.len().min(self.remaining.saturating_add(1) as usize);
        let n = self.inner.read(&mut buf[..max])?;
        if n as u64 > self.remaining {
            return Err(std::io::Error::other(
                "crate exceeds the maximum unpacked size",
            ));
        }
        self.remaining -= n as u64;
        if let Some(budget) = self.metadata_budget.get() {
            let budget = budget.checked_sub(n as u64).ok_or_else(|| {
                std::io::Error::other(format!(
                    "the metadata (long name, long link or pax headers) of an entry exceeds {} bytes",
                    MAX_ENTRY_METADATA_SIZE
                ))
            })?;
            self.metadata_budget.set(Some(budget));
        }
        Ok(n)
    }
}

/// Check that `data` is a well-formed `.crate` for `name`@`vers`: a
/// gzip-compressed tar archive with all entries below `<name>-<vers>/`,
/// containing `<name>-<vers>/Cargo.toml` whose package name and version
/// match the publish metadata (see issue #65). At most
/// `max_unpacked_size` bytes are decompressed.
///
/// Cargo performs the same checks when it unpacks a downloaded crate, so
/// accepting such an upload would only defer the failure to every
/// consumer -- and, since versions cannot be republished (issue #35),
/// poison the index permanently.
fn validate_crate_tarball_with_limit(
    data: &[u8],
    name: &str,
    vers: &str,
    max_unpacked_size: u64,
) -> Result<()> {
    use std::io::Read as _;
    use std::path::Component;

    let prefix = PathBuf::from(format!("{}-{}", name, vers));
    let manifest_path = prefix.join("Cargo.toml");
    let decoder = flate2::bufread::GzDecoder::new(data);
    let metadata_budget = Cell::new(None);
    let mut archive = tar::Archive::new(LimitedReader {
        inner: decoder,
        remaining: max_unpacked_size,
        metadata_budget: &metadata_budget,
    });

    let invalid = "crate file is not a valid gzip-compressed tar archive";
    let mut manifest = None;
    // The sum of the (logical) sizes of all entries. Checked in addition
    // to the decompressed byte count, which alone does not cover data
    // `tar` synthesizes itself (e.g. holes of sparse entries).
    let mut total_size = 0u64;
    let mut entries = archive.entries().context(invalid)?;
    loop {
        // Every iteration below reads its entry to the end, so advancing
        // to the next one only reads padding, headers and metadata.
        metadata_budget.set(Some(MAX_ENTRY_METADATA_SIZE));
        let entry = entries.next();
        metadata_budget.set(None);
        let Some(entry) = entry else { break };
        let mut entry = entry.context(invalid)?;
        let entry_type = entry.header().entry_type();
        // pax global headers carry no file; tools like `git archive` emit
        // them, and they have no meaningful path. (GNU long names and
        // local pax headers are consumed by `tar` itself.)
        if entry_type == tar::EntryType::XGlobalHeader {
            std::io::copy(&mut entry, &mut std::io::sink()).context(invalid)?;
            continue;
        }
        let path = entry
            .path()
            .context("crate file contains an entry with an invalid path")?
            .into_owned();
        ensure!(
            path.starts_with(&prefix)
                && path.components().all(|c| matches!(c, Component::Normal(_))),
            "crate file contains `{}`, which is not below `{}/`",
            path.display(),
            prefix.display()
        );
        // `cargo package` only ever emits regular files (and possibly
        // directories). Anything else -- links, sparse or contiguous
        // files, devices, unknown types -- is rejected: links and
        // unknown types could shadow the validated `Cargo.toml` when
        // cargo unpacks the crate, and sparse holes bypass the size
        // limit below.
        ensure!(
            matches!(
                entry_type,
                tar::EntryType::Regular | tar::EntryType::Directory
            ),
            "crate file contains `{}`, which is not a regular file or directory",
            path.display()
        );
        total_size = total_size.saturating_add(entry.size());
        ensure!(
            total_size <= max_unpacked_size,
            "crate exceeds the maximum unpacked size"
        );

        if path == manifest_path {
            ensure!(
                entry_type == tar::EntryType::Regular,
                "`{}` in crate file is not a regular file",
                manifest_path.display()
            );
            ensure!(
                manifest.is_none(),
                "crate file contains `{}` more than once",
                manifest_path.display()
            );
            ensure!(
                entry.size() <= MAX_CRATE_MANIFEST_SIZE,
                "`{}` in crate file is too large ({} bytes, the limit is {})",
                manifest_path.display(),
                entry.size(),
                MAX_CRATE_MANIFEST_SIZE
            );
            let mut contents = String::new();
            entry.read_to_string(&mut contents).with_context(|| {
                format!(
                    "failed to read `{}` from crate file",
                    manifest_path.display()
                )
            })?;
            manifest = Some(contents);
        } else {
            // On case-insensitive file systems, e.g. `cargo.toml` would
            // replace the validated `Cargo.toml` on unpack.
            ensure!(
                !path
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&manifest_path.to_string_lossy()),
                "crate file contains `{}`, which conflicts with `{}`",
                path.display(),
                manifest_path.display()
            );
            // Read (and discard) every entry so that corruption anywhere
            // in the compressed stream is detected and the size limit
            // applies to the whole archive.
            std::io::copy(&mut entry, &mut std::io::sink()).context(invalid)?;
        }
    }
    // Drain the rest of the gzip stream so its trailer (CRC32 and size)
    // is verified, too, and refuse trailing garbage after it.
    let mut reader = archive.into_inner();
    std::io::copy(&mut reader, &mut std::io::sink()).context(invalid)?;
    ensure!(
        reader.inner.into_inner().is_empty(),
        "crate file contains trailing data after the gzip stream"
    );

    let manifest = manifest
        .with_context(|| format!("crate file does not contain `{}`", manifest_path.display()))?;
    let manifest = toml::from_str::<toml::Table>(&manifest).with_context(|| {
        format!(
            "failed to parse `{}` in crate file",
            manifest_path.display()
        )
    })?;
    let package = manifest
        .get("package")
        .or_else(|| manifest.get("project"))
        .and_then(toml::Value::as_table)
        .with_context(|| {
            format!(
                "`{}` in crate file has no [package] section",
                manifest_path.display()
            )
        })?;
    let field = |key: &str| package.get(key).and_then(toml::Value::as_str);

    let manifest_name = field("name");
    ensure!(
        manifest_name == Some(name),
        "crate name in `{}` ({}) does not match the published name `{}`",
        manifest_path.display(),
        manifest_name.map_or_else(|| "missing".to_string(), |n| format!("`{}`", n)),
        name
    );
    let manifest_vers = field("version");
    ensure!(
        manifest_vers == Some(vers),
        "crate version in `{}` ({}) does not match the published version `{}`",
        manifest_path.display(),
        manifest_vers.map_or_else(|| "missing".to_string(), |v| format!("`{}`", v)),
        vers
    );
    Ok(())
}

/// [`validate_crate_tarball_with_limit`] with the default size limit.
fn validate_crate_tarball(data: &[u8], name: &str, vers: &str) -> Result<()> {
    validate_crate_tarball_with_limit(data, name, vers, MAX_CRATE_UNPACKED_SIZE)
}

/// Extract and parse the JSON metadata of a publish request from a `Bytes` object.
fn parse_metadata(bytes: &mut Bytes, json_length: usize) -> Result<MetaData> {
    ensure!(bytes.len() >= json_length, "insufficient data in body");
    let json_body = bytes.split_to(json_length);
    let metadata = from_slice::<MetaData>(&json_body).context("failed to parse JSON metadata")?;
    Ok(metadata)
}

/// Infer the path to a crate inside the index from its name.
///
/// As mandated by the cargo index format, the path is derived from the
/// *lowercased* name, which is what cargo uses for lookups (see issue
/// #48). The same layout is used for `.crate` storage.
pub fn crate_path(name: &str) -> PathBuf {
    raw_crate_path(&name.to_ascii_lowercase())
}

/// The pre-#48 path layout, using `name` exactly as given. Only used to
/// locate legacy mixed-case files for migration.
fn raw_crate_path(name: &str) -> PathBuf {
    // Should have been verified already at this point.
    debug_assert!(name.is_ascii());

    fn to_str(c: &u8) -> &str {
        str_from_utf8(slice_from_ref(c)).unwrap()
    }

    match name.as_bytes() {
        [] => unreachable!(),
        [_] => PathBuf::from("1"),
        [_, _] => PathBuf::from("2"),
        [c, _, _] => ["3", to_str(c)].iter().collect(),
        [c1, c2, c3, c4, ..] => [
            format!("{}{}", to_str(c1), to_str(c2)),
            format!("{}{}", to_str(c3), to_str(c4)),
        ]
        .iter()
        .collect(),
    }
}

/// Read the actual crate data from the request.
fn read_crate(bytes: &mut Bytes, crate_length: usize) -> Result<Bytes> {
    ensure!(bytes.len() >= crate_length, "not enough data for crate");

    let data = bytes.split_to(crate_length);
    Ok(data)
}

/// Check whether `entries` already contains an entry for the given
/// `name`+`vers` pair, regardless of any other field (in particular,
/// regardless of `cksum`).
///
/// This must be used instead of relying on `Entries::insert`'s return
/// value for duplicate detection: `Entry` derives equality over *all*
/// its fields, so `insert` alone cannot tell "an identical re-upload of
/// an existing version" and "a different, divergent upload for a
/// version that doesn't exist yet in this crate's history" apart from
/// a genuinely new version (see issue #35).
fn version_already_published(entries: &Entries, name: &str, vers: &str) -> bool {
    entries
        .iter()
        .any(|existing| existing.name == name && existing.vers == vers)
}

/// Atomically replace the file at `path` with `data`.
///
/// The data is written in full (`write_all`) to a temporary file in the
/// same directory, flushed to disk, and then renamed over `path`, so
/// readers never observe a partially written file (see issue #43).
pub(crate) fn write_file_atomically(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path
        .parent()
        .with_context(|| format!("{} has no parent directory", path.display()))?;
    let mut builder = tempfile::Builder::new();
    // `NamedTempFile` defaults to mode 0600; use the same mode a plain
    // `File::create` would (0666 minus umask), as before issue #43.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(std::fs::Permissions::from_mode(0o666));
    }
    let mut tmp = builder
        .tempfile_in(dir)
        .with_context(|| format!("failed to create temporary file in {}", dir.display()))?;
    tmp.write_all(data)
        .with_context(|| format!("failed to write temporary file for {}", path.display()))?;
    tmp.as_file()
        .sync_all()
        .with_context(|| format!("failed to sync temporary file for {}", path.display()))?;
    tmp.persist(path)
        .map_err(|err| err.error)
        .with_context(|| format!("failed to move temporary file to {}", path.display()))?;
    // Best effort: also persist the rename itself.
    if let Ok(dir) = File::open(dir) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Best effort: remove `dir` and its ancestors below `root` as long as
/// they are empty (`remove_dir` refuses to remove non-empty ones).
pub(crate) fn remove_empty_dirs(dir: &Path, root: &Path) {
    let mut dir = Some(dir);
    while let Some(current) = dir.filter(|d| d.starts_with(root) && *d != root) {
        if std::fs::remove_dir(current).is_err() {
            break;
        }
        dir = current.parent();
    }
}

/// Undo the file system changes of a failed publish: restore the crate's
/// index file to `previous_index` (or remove it if it did not exist
/// before) and, if this publish wrote it, remove the crate file. Failures
/// are logged, as there is nothing better to do with them at this point.
pub(crate) fn rollback_publish(
    crate_meta_path: &Path,
    previous_index: Option<&str>,
    crate_file_path: Option<&Path>,
) {
    let result = match previous_index {
        Some(previous) => write_file_atomically(crate_meta_path, previous.as_bytes()),
        None => match std::fs::remove_file(crate_meta_path) {
            Err(err) if err.kind() != ErrorKind::NotFound => Err(err.into()),
            _ => Ok(()),
        },
    };
    if let Err(err) = result {
        warn!(
            "failed to restore index file {} during rollback: {:#}",
            crate_meta_path.display(),
            err
        );
    }

    if let Some(crate_file_path) = crate_file_path {
        match std::fs::remove_file(crate_file_path) {
            Err(err) if err.kind() != ErrorKind::NotFound => warn!(
                "failed to remove crate file {} during rollback: {}",
                crate_file_path.display(),
                err
            ),
            _ => (),
        }
    }
}

/// PUT handler for the `/api/v1/crates/new` endpoint.
///
/// The read-check-write-commit sequence runs under the index's publish
/// lock, and on failure all file system changes are rolled back (see
/// issue #43). Fails with [`Busy`] if `queue` is full or does not move on.
// Note that in here we leak paths in errors. Right now that's by
// design, but if we ever were to change our security model and assume
// bad-faith actors attempting to publish and do other things, that may
// not be so wise.
pub(crate) async fn publish_crate(
    mut body: Bytes,
    index: Arc<Index>,
    crates_folder: &Path,
    queue: &PublishQueue,
) -> Result<()> {
    // Held until the crate is stored, even if the client disconnects.
    let slot = queue
        .slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| Busy("too many publishes are in progress, retry later"))?;
    // Wait before parsing anything, so that a waiting publish holds no more
    // than its body.
    let permit = tokio::time::timeout(queue.max_wait, queue.validations.clone().acquire_owned())
        .await
        .map_err(|_| Busy("the publish waited too long for other publishes, retry later"))??;

    let json_length = parse_u32(&mut body)
        .context("failed to read JSON length")?
        .try_into()
        .unwrap();

    let metadata = parse_metadata(&mut body, json_length).context("failed to read JSON body")?;
    let crate_name = metadata.name.clone();
    let crate_vers = metadata.vers.clone();

    // Validate both the crate name and version before they are used to
    // construct any file system paths below. Without this, a crafted
    // name or version (e.g. containing `../`) could be used to write or
    // read files outside the intended crates directory (see issue #27).
    ensure!(
        is_valid_crate_name(&crate_name),
        "crate name '{}' is invalid: only ASCII alphanumeric characters, '-', and '_' are allowed",
        crate_name
    );
    ensure!(
        is_valid_crate_version(&crate_vers),
        "crate version '{}' is invalid: only ASCII alphanumeric characters, '-', '_', '.', and '+' are allowed",
        crate_vers
    );

    let crate_length = parse_u32(&mut body)
        .context("failed to read crate length")?
        .try_into()
        .unwrap();

    let data = read_crate(&mut body, crate_length).context("failed to read crate data")?;

    // Reject corrupt or mismatched crates before anything is written
    // (issue #65). Decompressing is CPU-bound, so keep it off the async
    // worker threads.
    let slot = {
        let data = data.clone();
        let (name, vers) = (crate_name.clone(), crate_vers.clone());
        tokio::task::spawn_blocking(move || {
            // Held until the work is done, even if the client disconnects.
            let _permit = permit;
            validate_crate_tarball(&data, &name, &vers).map(|()| slot)
        })
        .await
        .context("crate validation task failed")?
        .context("invalid crate file")?
    };

    let entry = Entry::from((metadata, data.deref()));

    if !body.is_empty() {
        warn!("body has {} bytes left", body.len());
    }

    // Run the actual store on its own task: if the client disconnects,
    // warp drops this future, and we must not be cancelled half-way
    // between writing the index file and committing it (or rolling back).
    let crates_folder = crates_folder.to_path_buf();
    crate::critical::spawn(async move {
        let _slot = slot;
        store_crate(index, crates_folder, crate_name, crate_vers, entry, data).await
    })
    .await
    .context("publish task failed")?
}

/// Read a crate's index file at `path` and return the crate name as
/// recorded in its entries (i.e., with its original spelling).
fn recorded_crate_name(path: &Path) -> Result<Option<String>> {
    let entries = read_entries(path)?;
    Ok(entries.iter().next().map(|entry| entry.name.clone()))
}

/// Find an already published crate whose name is the same as `name`
/// after normalization (ASCII case-insensitive, `-` == `_`) but which is
/// spelled differently. Returns that crate's recorded name, if any.
///
/// Only the index directories that can possibly hold such a crate are
/// inspected: [`crate_path`] depends on (at most) the first four
/// characters of the lowercased name, so we enumerate all `-`/`_`
/// variants of those (at most 16 directories).
pub(crate) fn find_conflicting_crate(index_root: &Path, name: &str) -> Result<Option<String>> {
    let lower = name.to_ascii_lowercase();
    let normalized = normalized_crate_name(name);
    let prefix_len = match lower.len() {
        0..=2 => 0,
        3 => 1,
        _ => 4,
    };

    let mut prefixes = vec![String::new()];
    for b in lower.bytes().take(prefix_len) {
        let choices: Vec<char> = match b {
            b'-' | b'_' => vec!['-', '_'],
            b => vec![b as char],
        };
        prefixes = prefixes
            .iter()
            .flat_map(|prefix| {
                choices.iter().map(move |c| {
                    let mut prefix = prefix.clone();
                    prefix.push(*c);
                    prefix
                })
            })
            .collect();
    }

    for prefix in prefixes {
        // Any name with this prefix and the same length maps to the same
        // directory; pad with a placeholder to compute it.
        let probe = format!("{}{}", prefix, "x".repeat(lower.len() - prefix.len()));
        let dir = index_root.join(crate_path(&probe));
        let iter = match std::fs::read_dir(&dir) {
            Ok(iter) => iter,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to read directory {}", dir.display()))
            }
        };
        for dir_entry in iter {
            let dir_entry =
                dir_entry.with_context(|| format!("failed to read directory {}", dir.display()))?;
            let file_name = dir_entry.file_name();
            let Some(file_name) = file_name.to_str() else {
                continue;
            };
            if !is_valid_crate_name(file_name) || normalized_crate_name(file_name) != normalized {
                continue;
            }
            if !dir_entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            if let Some(existing) = recorded_crate_name(&dir_entry.path())? {
                if existing != name {
                    return Ok(Some(existing));
                }
            }
        }
    }
    Ok(None)
}

/// Read and parse the crate index file at `path`.
fn read_entries(path: &Path) -> Result<Entries> {
    let contents = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    contents
        .try_into()
        .with_context(|| format!("failed to parse index file {}", path.display()))
}

/// Recursively collect all regular files below `dir`, skipping entries
/// whose name starts with a `.` (in particular `.git`).
fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for dir_entry in std::fs::read_dir(dir)
        .with_context(|| format!("failed to read directory {}", dir.display()))?
    {
        let dir_entry =
            dir_entry.with_context(|| format!("failed to read directory {}", dir.display()))?;
        if dir_entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let file_type = dir_entry
            .file_type()
            .with_context(|| format!("failed to stat {}", dir_entry.path().display()))?;
        if file_type.is_dir() {
            collect_files(&dir_entry.path(), out)?;
        } else if file_type.is_file() {
            out.push(dir_entry.path());
        }
    }
    Ok(())
}

/// Whether `a` and `b` refer to the same existing file (e.g. on a
/// case-insensitive file system). Compares file identities rather than
/// canonicalized paths, which keep the given spelling on Linux casefold
/// directories (issue #50).
fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        matches!(
            (std::fs::metadata(a), std::fs::metadata(b)),
            (Ok(a), Ok(b)) if a.dev() == b.dev() && a.ino() == b.ino()
        )
    }
    #[cfg(not(unix))]
    {
        matches!(
            (std::fs::canonicalize(a), std::fs::canonicalize(b)),
            (Ok(a), Ok(b)) if a == b
        )
    }
}

/// Move `from` to `to`, creating `to`'s parent directories and removing
/// directories below `root` left empty by the move.
fn move_file(from: &Path, to: &Path, root: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    std::fs::rename(from, to)
        .with_context(|| format!("failed to move {} to {}", from.display(), to.display()))?;
    if let Some(parent) = from.parent() {
        remove_empty_dirs(parent, root);
    }
    Ok(())
}

/// Prefix of the temporary name used while renaming a file or directory
/// to a different case (see [`rename_case`]). The rest of the name is the
/// final name, so an interrupted rename can be completed (see
/// [`complete_case_renames`]). Starts with a `.`, so [`collect_files`]
/// skips it.
const CASE_RENAME_PREFIX: &str = ".case-rename-";

/// On a case-insensitive file system, give the existing file `to`
/// (relative to `root`) exactly the spelling of `to`, renaming every path
/// component whose spelling on disk differs only in case (issue #50).
///
/// A rename to a name that only differs in case is a no-op on some
/// case-insensitive file systems (e.g. Linux casefold directories), so
/// each component is renamed via a temporary name first.
#[cfg(test)]
fn rename_case(root: &Path, to: &Path) -> Result<()> {
    rename_case_cached(&mut DirCache::default(), root, to)
}

/// [`rename_case`], looking up spellings in (and invalidating) `cache`.
fn rename_case_cached(cache: &mut DirCache, root: &Path, to: &Path) -> Result<()> {
    let mut dir = root.to_path_buf();
    for component in to.components() {
        let wanted = component
            .as_os_str()
            .to_str()
            .with_context(|| format!("{} is not valid UTF-8", to.display()))?;
        let actual = find_spelling(cache, &dir, wanted)?
            .with_context(|| format!("{} does not exist", dir.join(wanted).display()))?;
        if actual != wanted {
            cache.invalidate();
            let tmp = dir.join(format!("{CASE_RENAME_PREFIX}{wanted}"));
            ensure!(
                tmp.symlink_metadata().is_err(),
                "cannot rename {} to {}: temporary path {} already exists",
                dir.join(&actual).display(),
                dir.join(wanted).display(),
                tmp.display()
            );
            std::fs::rename(dir.join(&actual), &tmp).with_context(|| {
                format!(
                    "failed to move {} to {}",
                    dir.join(&actual).display(),
                    tmp.display()
                )
            })?;
            std::fs::rename(&tmp, dir.join(wanted)).with_context(|| {
                format!(
                    "failed to move {} to {}",
                    tmp.display(),
                    dir.join(wanted).display()
                )
            })?;
        }
        dir.push(wanted);
    }
    Ok(())
}

/// One directory's entries, indexed for exact and ASCII case-insensitive
/// lookups (issue #75).
struct DirListing {
    exact: HashSet<OsString>,
    /// UTF-8 entry names by their ASCII-lowercase form, in `read_dir`
    /// order.
    by_lower: HashMap<String, Vec<String>>,
}

impl DirListing {
    fn read(dir: &Path) -> std::io::Result<Self> {
        let mut listing = Self {
            exact: HashSet::new(),
            by_lower: HashMap::new(),
        };
        for entry in std::fs::read_dir(dir)?.filter_map(|entry| entry.ok()) {
            let name = entry.file_name();
            if let Some(name) = name.to_str() {
                listing
                    .by_lower
                    .entry(name.to_ascii_lowercase())
                    .or_default()
                    .push(name.to_owned());
            }
            listing.exact.insert(name);
        }
        Ok(listing)
    }
}

/// Directory listings read at most once each, so that checking every
/// committed path against the disk takes linear rather than quadratic
/// time in the number of entries per directory (issue #75). Anything
/// that changes the file system must call [`DirCache::invalidate`].
#[derive(Default)]
struct DirCache {
    dirs: HashMap<PathBuf, std::result::Result<DirListing, String>>,
    /// Number of directories actually read.
    reads: usize,
}

impl DirCache {
    fn listing(&mut self, dir: &Path) -> Result<&DirListing> {
        if !self.dirs.contains_key(dir) {
            self.reads += 1;
            let listing = DirListing::read(dir).map_err(|err| err.to_string());
            self.dirs.insert(dir.to_path_buf(), listing);
        }
        match &self.dirs[dir] {
            Ok(listing) => Ok(listing),
            Err(err) => Err(anyhow!("{err}"))
                .with_context(|| format!("failed to read directory {}", dir.display())),
        }
    }

    fn invalidate(&mut self) {
        self.dirs.clear();
    }
}

/// The spelling of the entry of `dir` named `wanted`: `wanted` itself if
/// that exists exactly, else an entry differing only in ASCII case.
fn find_spelling(cache: &mut DirCache, dir: &Path, wanted: &str) -> Result<Option<String>> {
    let listing = cache.listing(dir)?;
    if listing.exact.contains(OsStr::new(wanted)) {
        return Ok(Some(wanted.to_owned()));
    }
    Ok(listing
        .by_lower
        .get(&wanted.to_ascii_lowercase())
        .and_then(|names| names.first())
        .cloned())
}

/// The spelling on disk of the existing path `relative` below `root`,
/// matching each component exactly or else ignoring ASCII case.
fn spelling_on_disk(cache: &mut DirCache, root: &Path, relative: &Path) -> Option<PathBuf> {
    let mut actual = PathBuf::new();
    for component in relative.components() {
        let wanted = component.as_os_str().to_str()?;
        actual.push(find_spelling(cache, &root.join(&actual), wanted).ok()??);
    }
    Some(actual)
}

/// Number of committed paths per ASCII-lowercased spelling, for
/// [`has_committed_case_duplicates`].
fn committed_case_counts(committed: &[PathBuf]) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for path in committed.iter().filter_map(|path| path.to_str()) {
        *counts.entry(path.to_ascii_lowercase()).or_default() += 1;
    }
    counts
}

/// Whether the committed paths (counted by [`committed_case_counts`])
/// hold more than one path equal to `target` ignoring ASCII case:
/// case-variant duplicates committed before #48 (e.g. on a case-sensitive
/// host), which a case-insensitive file system cannot tell apart. Moving
/// either to `target` would merge them, losing one crate (issue #50).
fn has_committed_case_duplicates(case_counts: &HashMap<String, usize>, target: &Path) -> bool {
    let Some(target) = target.to_str() else {
        return true;
    };
    case_counts
        .get(&target.to_ascii_lowercase())
        .is_some_and(|count| *count > 1)
}

/// Complete [`rename_case`] renames interrupted between their two steps
/// below `dir` (which would otherwise leave files hidden behind a
/// temporary dot-name). Only the depths at which crate paths have
/// components (at most two directories and a file) are inspected.
/// Renames left incomplete because the target exists are counted in
/// `leftovers`.
fn complete_case_renames(dir: &Path, depth: usize, leftovers: &mut usize) -> Result<()> {
    let iter = match std::fs::read_dir(dir) {
        Ok(iter) => iter,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to read directory {}", dir.display()))
        }
    };
    let mut subdirs = Vec::new();
    for dir_entry in iter {
        let dir_entry =
            dir_entry.with_context(|| format!("failed to read directory {}", dir.display()))?;
        let name = dir_entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let mut path = dir_entry.path();
        if let Some(wanted) = name.strip_prefix(CASE_RENAME_PREFIX) {
            let target = dir.join(wanted);
            if is_valid_crate_name(wanted) || is_crate_file_name(wanted) {
                if target.exists() {
                    warn!(
                        "not completing rename of {} to {}: target already exists",
                        path.display(),
                        target.display()
                    );
                    *leftovers += 1;
                    continue;
                }
                std::fs::rename(&path, &target).with_context(|| {
                    format!("failed to move {} to {}", path.display(), target.display())
                })?;
                path = target;
            }
        } else if name.starts_with('.') {
            continue;
        }
        if depth > 0 && path.is_dir() && !path.is_symlink() {
            subdirs.push(path);
        }
    }
    for subdir in subdirs {
        complete_case_renames(&subdir, depth - 1, leftovers)?;
    }
    Ok(())
}

/// Whether `name` looks like a `.crate` file name.
fn is_crate_file_name(name: &str) -> bool {
    name.strip_suffix(".crate").is_some_and(|stem| {
        !stem.is_empty()
            && stem
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.+".contains(&b))
            && !stem.contains("..")
    })
}

/// Whether `relative` exists below `root` spelled exactly like this (on
/// a case-insensitive file system, `Path::exists` also matches other
/// spellings).
fn exists_exactly(cache: &mut DirCache, root: &Path, relative: &Path) -> bool {
    let mut dir = root.to_path_buf();
    for component in relative.components() {
        let wanted = component.as_os_str();
        let found = cache
            .listing(&dir)
            .map(|listing| listing.exact.contains(wanted))
            .unwrap_or(false);
        if !found {
            return false;
        }
        dir.push(wanted);
    }
    true
}

/// What a migration run left behind or did, besides the moves.
#[derive(Default)]
struct MigrationState {
    /// Index paths (relative to the index root) moved so far, as (old,
    /// new) pairs, so the caller can commit them even if a later move
    /// fails.
    moves: Vec<(PathBuf, PathBuf)>,
    /// Number of files the migration had to leave alone, either for
    /// manual resolution (case collisions, blocked renames) or because it
    /// could not see or read them, which may be temporary. A run with
    /// leftovers is not a complete migration.
    leftovers: usize,
    /// Directory listings, shared by all phases of a run (issue #75).
    cache: DirCache,
}

/// Whether `relative` (to the index root) is where the index file of a
/// crate named like its file name belongs, in the lowercase or the legacy
/// layout. Files elsewhere (e.g. `LICENSE` in the root) are no index files
/// unless their contents say so.
fn is_index_file_path(relative: &Path) -> bool {
    let Some(name) = relative.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    is_valid_crate_name(name)
        && relative
            .as_os_str()
            .eq_ignore_ascii_case(crate_path(name).join(name))
}

/// Whether [`read_entries`] failed to read the file, rather than to make
/// sense of its contents (`InvalidData`: not UTF-8).
fn is_read_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<std::io::Error>()
        .is_some_and(|err| err.kind() != ErrorKind::InvalidData)
}

/// Whether a regular file exists at `path`; an error if that cannot be
/// determined (unlike `Path::is_file`).
fn try_is_file(path: &Path) -> std::io::Result<bool> {
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(metadata.is_file()),
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(false)
        }
        Err(err) => Err(err),
    }
}

/// Move index and `.crate` files stored under a mixed-case name (as done
/// before issue #48) to their lowercase location. Index paths (relative
/// to `index_root`) that were moved are appended to `state.moves` as
/// (old, new) pairs as they are moved, so the caller can commit them even
/// if a later move fails. `committed` lists the paths in the index's
/// `HEAD`.
fn migrate_legacy_paths_blocking(
    index_root: &Path,
    crates_folder: &Path,
    committed: &[PathBuf],
    state: &mut MigrationState,
) -> Result<()> {
    complete_case_renames(index_root, 2, &mut state.leftovers)?;
    complete_case_renames(crates_folder, 2, &mut state.leftovers)?;

    let case_counts = committed_case_counts(committed);
    let mut files = Vec::new();
    collect_files(index_root, &mut files)?;
    files.sort();
    // `.crate` files found at neither path: how many, and the first one.
    // Summarized in one warning, as a missing crates folder affects all.
    let mut missing: Option<(usize, PathBuf)> = None;

    for file in files {
        let Ok(relative) = file.strip_prefix(index_root).map(Path::to_path_buf) else {
            continue;
        };
        let Some(file_name) = relative.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // Only consider files that look like crate index files; this
        // skips `config.json` and anything else that may live here.
        if !is_valid_crate_name(file_name) {
            continue;
        }
        let entries = match read_entries(&file) {
            Ok(entries) => entries,
            Err(err) => {
                warn!("not migrating {}: {:#}", file.display(), err);
                // A later run can migrate it once it is readable or
                // repaired. Unparsable files that are not at the path of
                // an index file (e.g. `LICENSE`) are something else and
                // must not block the marker forever.
                if is_read_error(&err) || is_index_file_path(&relative) {
                    state.leftovers += 1;
                }
                continue;
            }
        };
        let Some(name) = entries.iter().next().map(|entry| entry.name.clone()) else {
            // An empty index file has lost its contents.
            if is_index_file_path(&relative) {
                warn!("not migrating {}: file is empty", file.display());
                state.leftovers += 1;
            }
            continue;
        };
        if !is_valid_crate_name(&name) || !name.eq_ignore_ascii_case(file_name) {
            continue;
        }

        let expected = crate_path(&name).join(index_file_name(&name));
        if relative != expected {
            let target = index_root.join(&expected);
            if target.exists() {
                if same_file(&file, &target)
                    && !has_committed_case_duplicates(&case_counts, &expected)
                {
                    // Case-insensitive file system: the lowercase path
                    // names this very file, so fix the spelling on disk
                    // (packs copy it; it may already be right if a
                    // sibling's move renamed the directories) and move it
                    // in git (issue #50).
                    if !exists_exactly(&mut state.cache, index_root, &expected) {
                        rename_case_cached(&mut state.cache, index_root, &expected)?;
                    }
                    state.moves.push((relative.clone(), expected));
                } else {
                    warn!(
                        "cannot move index file {} to {}: target already exists; \
                         resolve the conflicting crates manually",
                        file.display(),
                        target.display()
                    );
                    state.leftovers += 1;
                    // The lowercase location belongs to a *different*
                    // crate (a pre-#48 case collision). Its `.crate`
                    // namespace must not receive this crate's files:
                    // they would be served as, and could later be
                    // overwritten by publishes of, the other crate.
                    // Leave everything of this crate where it is.
                    continue;
                }
            } else {
                state.cache.invalidate();
                move_file(&file, &target, index_root)?;
                state.moves.push((relative.clone(), expected));
            }
        }

        for entry in entries.iter().filter(|entry| entry.name == name) {
            if !is_valid_crate_name(&entry.name) || !is_valid_crate_version(&entry.vers) {
                continue;
            }
            let old = crates_folder
                .join(raw_crate_path(&entry.name))
                .join(format!("{}-{}.crate", entry.name, entry.vers));
            let new_relative =
                crate_path(&entry.name).join(crate_file_name(&entry.name, &entry.vers));
            let new = crates_folder.join(&new_relative);
            if old == new {
                continue;
            }
            // Unless the file is at one of the two paths, it may only be
            // temporarily out of sight (e.g. crates folder not mounted).
            match try_is_file(&old) {
                Ok(true) => (),
                Ok(false) => {
                    if !new.is_file() {
                        state.leftovers += 1;
                        missing.get_or_insert((0, new)).0 += 1;
                    }
                    continue;
                }
                Err(err) => {
                    warn!("cannot check crate file {}: {}", old.display(), err);
                    state.leftovers += 1;
                    continue;
                }
            }
            if new.exists() {
                if same_file(&old, &new) {
                    if !exists_exactly(&mut state.cache, crates_folder, &new_relative) {
                        rename_case_cached(&mut state.cache, crates_folder, &new_relative)?;
                    }
                } else {
                    warn!(
                        "cannot move crate file {} to {}: target already exists",
                        old.display(),
                        new.display()
                    );
                    state.leftovers += 1;
                }
                continue;
            }
            state.cache.invalidate();
            move_file(&old, &new, crates_folder)?;
        }
    }
    if let Some((count, first)) = missing {
        warn!(
            "{} crate file(s) listed in the index not found, e.g. {}",
            count,
            first.display()
        );
    }
    Ok(())
}

/// Find committed index paths that must be moved in git without moving
/// anything on disk, appending them to `state.moves`. Runs after
/// [`migrate_legacy_paths_blocking`], whether or not that succeeded, and
/// only reads the file system.
fn find_committed_moves(index_root: &Path, committed: &[PathBuf], state: &mut MigrationState) {
    let committed_set: HashSet<&Path> = committed.iter().map(PathBuf::as_path).collect();
    let case_counts = committed_case_counts(committed);
    let mut moved: HashSet<PathBuf> = state.moves.iter().map(|(old, _)| old.clone()).collect();

    // Recover from an earlier run that moved index files but did not get
    // to commit them (crash or failed commit): a committed mixed-case
    // index file that no longer exists under that exact spelling while
    // its lowercase counterpart does (and is untracked) is committed as
    // moved, too. "Exact spelling" matters on case-insensitive file
    // systems, where the old path still resolves to the moved file.
    for path in committed {
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_valid_crate_name(file_name) || moved.contains(path) {
            continue;
        }
        // A committed index file that is gone from disk may come back, and
        // would have to be migrated then.
        let missing = is_index_file_path(path) && !index_root.join(path).is_file();
        let expected = crate_path(file_name).join(index_file_name(file_name));
        if missing && !index_root.join(&expected).is_file() {
            state.leftovers += 1;
            continue;
        }
        if &expected == path
            || committed_set.contains(expected.as_path())
            || exists_exactly(&mut state.cache, index_root, path)
        {
            continue;
        }
        // Only treat this as a completed move if the lowercase file is
        // the moved one, i.e. it records exactly the legacy spelling
        // (legacy files were named after the crate verbatim). A
        // different spelling there is another crate from a pre-#48 case
        // collision, and the deletion must not be committed as a move.
        let expected_path = index_root.join(&expected);
        if expected_path.is_file() {
            match recorded_crate_name(&expected_path) {
                Ok(Some(n)) if n == file_name => {
                    moved.insert(path.clone());
                    state.moves.push((path.clone(), expected));
                }
                // A different crate there: a case collision.
                Ok(Some(_)) => state.leftovers += 1,
                // Unreadable, unparsable or empty: cannot tell (yet).
                _ if missing => state.leftovers += 1,
                _ => (),
            }
        }
    }

    // On a case-insensitive file system, renaming a directory changes the
    // spelling of everything below it, including committed files the
    // loop above did not handle (other crates' files, unparsable files).
    // With `core.ignorecase`, git would keep using the directory spelling
    // of any such leftover entry for the moved files, too, so move every
    // committed path whose spelling no longer matches the disk. The
    // `same_file` check limits this to paths that still resolve, i.e. to
    // case-insensitive file systems.
    for path in committed {
        if moved.contains(path) || exists_exactly(&mut state.cache, index_root, path) {
            continue;
        }
        let Some(actual) = spelling_on_disk(&mut state.cache, index_root, path) else {
            continue;
        };
        if &actual == path
            || !index_root.join(&actual).is_file()
            || !same_file(&index_root.join(path), &index_root.join(&actual))
        {
            continue;
        }
        if has_committed_case_duplicates(&case_counts, &actual) {
            // Case-variant duplicates committed before #48 (e.g. from a
            // case-sensitive host); only one of them can exist on this
            // file system. Leave them for manual resolution.
            warn!(
                "not moving {} to {} in the index: a case variant of it is committed, too; \
                 resolve the conflicting crates manually",
                path.display(),
                actual.display()
            );
            state.leftovers += 1;
            continue;
        }
        moved.insert(path.clone());
        state.moves.push((path.clone(), actual));
    }
}

/// Name of the marker file, in the index's git directory, recording that
/// the legacy path migration completed (issue #75). It is not part of
/// the index and is never packed.
const MIGRATION_MARKER: &str = "crates-registry-legacy-paths-migrated";

/// Contents of the migration marker for `crates_folder`: a marker written
/// for a different crates folder does not count.
fn migration_marker_contents(crates_folder: &Path) -> String {
    let crates_folder =
        std::fs::canonicalize(crates_folder).unwrap_or_else(|_| crates_folder.to_path_buf());
    format!(
        "legacy path migration v1 complete\ncrates folder: {}\n",
        crates_folder.display()
    )
}

/// Whether the index or crates folder may hold anything the migration
/// would act on (issue #75). Legacy files are named after crates with
/// upper case letters, so a registry whose committed index paths and
/// file names on disk contain no ASCII upper case letters, and whose
/// index files all sit at their [`crate_path`], has nothing to migrate.
/// Interrupted case renames ([`CASE_RENAME_PREFIX`]) and symlinks count
/// as something to migrate, as does anything this cannot classify; so do
/// upper case versions (`foo-1.0.0-RC1.crate`), which just means a full
/// scan the first time. Reads every directory once and no files.
fn may_need_migration(
    index_root: &Path,
    crates_folder: &Path,
    committed: &[PathBuf],
) -> Result<bool> {
    for path in committed {
        let Some(text) = path.to_str() else {
            return Ok(true);
        };
        if text.bytes().any(|b| b.is_ascii_uppercase()) {
            return Ok(true);
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            return Ok(true);
        };
        if is_valid_crate_name(file_name)
            && *path != crate_path(file_name).join(index_file_name(file_name))
        {
            return Ok(true);
        }
    }
    Ok(tree_may_need_migration(index_root, index_root, true)?
        || tree_may_need_migration(crates_folder, crates_folder, false)?)
}

/// [`may_need_migration`] for the files below `dir` (inside `root`).
/// Index files (`is_index`) must also sit at their [`crate_path`].
fn tree_may_need_migration(root: &Path, dir: &Path, is_index: bool) -> Result<bool> {
    let iter = match std::fs::read_dir(dir) {
        Ok(iter) => iter,
        Err(err) if err.kind() == ErrorKind::NotFound && dir == root => return Ok(false),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to read directory {}", dir.display()))
        }
    };
    for dir_entry in iter {
        let dir_entry =
            dir_entry.with_context(|| format!("failed to read directory {}", dir.display()))?;
        let file_name = dir_entry.file_name();
        let Some(name) = file_name.to_str() else {
            return Ok(true);
        };
        if name.starts_with(CASE_RENAME_PREFIX) {
            return Ok(true);
        }
        // Outside the index, dot names are never migrated. In it, the git
        // directory is not, but any other committed path may be moved
        // in git to its spelling on disk (see `find_committed_moves`).
        if name.starts_with('.') && (!is_index || (dir == root && name == ".git")) {
            continue;
        }
        if name.bytes().any(|b| b.is_ascii_uppercase()) {
            return Ok(true);
        }
        let path = dir_entry.path();
        let file_type = dir_entry
            .file_type()
            .with_context(|| format!("failed to stat {}", path.display()))?;
        if file_type.is_symlink() {
            // The scan follows symlinks when looking for `.crate` files;
            // rather than following them here, scan.
            return Ok(true);
        }
        if file_type.is_dir() {
            if tree_may_need_migration(root, &path, is_index)? {
                return Ok(true);
            }
        } else if is_index && file_type.is_file() && is_valid_crate_name(name) {
            let relative = path.strip_prefix(root).unwrap_or(&path);
            if relative != crate_path(name).join(index_file_name(name)) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// What [`migrate_legacy_paths_report`] did.
#[derive(Debug, Default)]
#[cfg_attr(not(test), allow(dead_code))]
struct MigrationReport {
    /// Whether the full scan ran (rather than being skipped by the
    /// marker or because there was nothing to migrate).
    scanned: bool,
    /// Directory listings read while checking paths (see [`DirCache`]).
    dir_reads: usize,
}

/// Outcome of the blocking part of a migration run.
enum MigrationRun {
    /// The marker exists: nothing was checked.
    Marked,
    /// Nothing could need migrating: nothing was scanned.
    NothingToMigrate,
    /// The full scan ran.
    Scanned(MigrationState, Result<()>),
}

/// Migrate index and `.crate` files stored under mixed-case paths (as
/// written before issue #48) to the lowercase layout cargo expects, and
/// commit the moved index files. Intended to run once on startup, before
/// serving requests.
///
/// The scan is skipped once a completed migration left its marker, or
/// when there is evidently nothing to migrate (issue #75). The marker is
/// only written after a scan that succeeded and accounted for every index
/// file and every `.crate` file of a mixed-case crate, so failed or
/// partial runs, or runs that could not see everything (unreadable files,
/// crates folder not mounted), check again. Finding nothing to migrate
/// writes no marker either: files may be missing only temporarily, and
/// that check is cheap. Mixed-case files
/// brought back later (e.g. by checking out a pre-#48 index) are not
/// migrated while the marker exists; delete it from the index's `.git`
/// directory to scan again.
pub async fn migrate_legacy_paths(index: &Index, crates_folder: &Path) -> Result<()> {
    migrate_legacy_paths_report(index, crates_folder)
        .await
        .map(|_| ())
}

async fn migrate_legacy_paths_report(
    index: &Index,
    crates_folder: &Path,
) -> Result<MigrationReport> {
    let _publish_guard = index.lock_publish().await?;

    let index_root = index.root().to_path_buf();
    let crates_folder = crates_folder.to_path_buf();
    let marker = index_root.join(".git").join(MIGRATION_MARKER);
    let marker_contents = migration_marker_contents(&crates_folder);
    let committed = index.committed_files().await?;
    let run = {
        let marker = marker.clone();
        let marker_contents = marker_contents.clone();
        tokio::task::spawn_blocking(move || {
            if std::fs::read_to_string(&marker).is_ok_and(|text| text == marker_contents) {
                return MigrationRun::Marked;
            }
            // If the check itself fails, the scan reports the problem.
            if let Ok(false) = may_need_migration(&index_root, &crates_folder, &committed) {
                return MigrationRun::NothingToMigrate;
            }
            let mut state = MigrationState::default();
            let result =
                migrate_legacy_paths_blocking(&index_root, &crates_folder, &committed, &mut state);
            find_committed_moves(&index_root, &committed, &mut state);
            MigrationRun::Scanned(state, result)
        })
        .await
        .context("index migration task failed")?
    };

    let (report, complete) = match run {
        MigrationRun::Marked | MigrationRun::NothingToMigrate => {
            return Ok(MigrationReport::default())
        }
        MigrationRun::Scanned(state, result) => {
            // Commit whatever was moved, even if a later move failed, so
            // the served index never lags behind the working tree.
            // Removals are explicit: on a case-insensitive file system
            // the old path still "exists" (issue #50).
            if !state.moves.is_empty() {
                let (removed, added): (Vec<_>, Vec<_>) = state.moves.into_iter().unzip();
                index
                    .commit_changes(
                        &added,
                        &removed,
                        "Move crate index files to lowercase paths",
                    )
                    .await
                    .context("failed to commit migrated index files")?;
            }
            result.context("failed to migrate mixed-case index/crate paths")?;
            let report = MigrationReport {
                scanned: true,
                dir_reads: state.cache.reads,
            };
            (report, state.leftovers == 0)
        }
    };

    if complete {
        let written = tokio::task::spawn_blocking(move || {
            write_file_atomically(&marker, marker_contents.as_bytes())
        })
        .await
        .context("migration marker task failed")
        .and_then(|result| result);
        if let Err(err) = written {
            // Not fatal: the next start just checks again.
            warn!("failed to write the migration marker: {:#}", err);
        }
    }
    Ok(report)
}

/// Store a validated crate: update its index file, write the crate file,
/// and commit, all under the index's publish lock and with rollback on
/// failure (see issue #43).
async fn store_crate(
    index: Arc<Index>,
    crates_folder: PathBuf,
    crate_name: String,
    crate_vers: String,
    entry: Entry,
    data: Bytes,
) -> Result<()> {
    let crate_meta_dir = index.root().join(crate_path(&crate_name));
    let crate_meta_path = crate_meta_dir.join(index_file_name(&crate_name));
    let crate_dir = crates_folder.join(crate_path(&crate_name));
    let crate_file_path = crate_dir.join(crate_file_name(&crate_name, &crate_vers));

    // Everything from reading the index file up to the git commit must
    // happen under the publish lock; otherwise concurrent publishes of
    // the same crate can lose each other's index updates and race the
    // duplicate-version check (issue #43).
    let _publish_guard = index.lock_publish().await?;

    // Names differing only in case or `-`/`_` denote the same crate;
    // refuse to register a look-alike of an existing crate (issue #48).
    if let Some(existing) = find_conflicting_crate(index.root(), &crate_name)? {
        anyhow::bail!(
            "crate name '{}' conflicts with existing crate '{}': crate names are compared \
             case-insensitively and with '-' and '_' treated as equal; publish under the \
             existing name (or ask the registry administrator to resolve the conflict)",
            crate_name,
            existing
        );
    }

    let previous_index = match std::fs::read_to_string(&crate_meta_path) {
        Ok(contents) => Some(contents),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to read {}", crate_meta_path.display()))
        }
    };

    let new_index = match &previous_index {
        Some(previous) => {
            let mut entries: Entries = previous.clone().try_into()?;

            // Reject republishing an already-uploaded version outright. Note
            // that `Entries` is a set keyed on *all* fields of `Entry`
            // (including `cksum`), not just `name`+`vers`. Relying on
            // `entries.insert(entry)` alone to detect "already published" is
            // therefore wrong in two ways: (1) an identical re-upload (same
            // cksum) makes `insert` return `false`, which used to be treated
            // as a silent, no-op success (see issue #35); and (2) a
            // same-version-but-different-content re-upload (different
            // cksum) makes `insert` return `true`, silently adding a second,
            // divergent `Entry` for the same `name`+`vers` into the index.
            // Real cargo registries treat *any* republish of an existing
            // version as an error, regardless of whether the content
            // changed, so check for an existing `name`+`vers` match
            // explicitly before touching the index or crate file at all.
            ensure!(
                !version_already_published(&entries, &crate_name, &crate_vers),
                "crate version {} of crate {} is already uploaded",
                crate_vers,
                crate_name
            );

            entries.insert(entry);
            TryInto::<String>::try_into(entries)?
        }
        None => to_string(&entry)?,
    };

    create_dir_all(&crate_meta_dir)
        .with_context(|| format!("failed to create directory {}", crate_meta_dir.display()))?;
    create_dir_all(&crate_dir)
        .with_context(|| format!("failed to create directory {}", crate_dir.display()))?;

    // Put the crate file in place first, so that the index never refers
    // to a missing or partially written crate. Done on the blocking pool
    // because it includes an fsync of up to the full body size.
    let crate_write = {
        let target = crate_file_path.clone();
        tokio::task::spawn_blocking(move || write_file_atomically(&target, &data))
            .await
            .context("crate file write task failed")
            .and_then(|result| result)
            .with_context(|| format!("failed to write crate file {}", crate_file_path.display()))
    };

    let crate_written = crate_write.is_ok();
    let result = match crate_write {
        Ok(()) => match write_file_atomically(&crate_meta_path, new_index.as_bytes()) {
            Ok(()) => index
                .add_and_commit(
                    vec![&crate_meta_path],
                    &format!("Add {} in version {}", crate_name, crate_vers),
                )
                .await
                .with_context(|| {
                    format!(
                        "failed to add {} and commit to git repository",
                        crate_meta_path.display()
                    )
                }),
            Err(err) => Err(err),
        },
        Err(err) => Err(err),
    };

    if let Err(err) = result {
        rollback_publish(
            &crate_meta_path,
            previous_index.as_deref(),
            crate_written.then_some(crate_file_path.as_path()),
        );
        // Don't leave behind directories created just for this publish.
        remove_empty_dirs(&crate_meta_dir, index.root());
        remove_empty_dirs(&crate_dir, &crates_folder);
        return Err(err);
    }

    Ok(())
}

/// Helpers for building publish request bodies in tests.
#[cfg(test)]
pub(crate) mod test_support {
    use std::io::Write as _;

    use bytes::Bytes;

    /// Build a minimal valid `.crate` (gzip'd tar) for `name`@`vers`
    /// whose `src/lib.rs` contains `payload`, so that different payloads
    /// yield different crate files/checksums. The output is
    /// deterministic.
    pub(crate) fn crate_tarball(name: &str, vers: &str, payload: &[u8]) -> Vec<u8> {
        let manifest = format!(
            "[package]\nname = \"{}\"\nversion = \"{}\"\nedition = \"2021\"\n",
            name, vers
        );
        tarball(&[
            (format!("{}-{}/Cargo.toml", name, vers), manifest.as_bytes()),
            (format!("{}-{}/src/lib.rs", name, vers), payload),
        ])
    }

    /// Build a gzip'd tar containing the given `(path, contents)` files.
    pub(crate) fn tarball(files: &[(String, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, contents) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_mtime(0);
            header.set_entry_type(tar::EntryType::Regular);
            builder.append_data(&mut header, path, *contents).unwrap();
        }
        let tar = builder.into_inner().unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&tar).unwrap();
        gz.finish().unwrap()
    }

    /// Assemble a publish request body from the JSON `metadata` and the
    /// raw crate `data`, using the cargo wire format (little-endian
    /// lengths).
    pub(crate) fn raw_publish_body(metadata: &serde_json::Value, data: &[u8]) -> Bytes {
        let json = metadata.to_string();
        let mut body = Vec::new();
        body.extend_from_slice(&(json.len() as u32).to_le_bytes());
        body.extend_from_slice(json.as_bytes());
        body.extend_from_slice(&(data.len() as u32).to_le_bytes());
        body.extend_from_slice(data);
        Bytes::from(body)
    }

    /// Default publish metadata for `name`@`vers`.
    pub(crate) fn metadata(name: &str, vers: &str) -> serde_json::Value {
        serde_json::json!({
            "name": name,
            "vers": vers,
            "deps": [],
            "features": {},
            "authors": [],
            "keywords": [],
            "categories": [],
            "badges": {},
        })
    }

    /// A publish request body for a valid crate `name`@`vers` built by
    /// [`crate_tarball`] from `payload`.
    pub(crate) fn publish_body(name: &str, vers: &str, payload: &[u8]) -> Bytes {
        raw_publish_body(&metadata(name, vers), &crate_tarball(name, vers, payload))
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::crate_tarball;
    use super::test_support::raw_publish_body;
    use super::*;

    use std::path::Path;

    #[test]
    fn parse_short_length() {
        let mut body = Bytes::from([255u8, 255, 255].as_ref());
        let err = parse_u32(&mut body).unwrap_err();
        assert_eq!(err.to_string(), "not enough data for u32");
    }

    #[test]
    fn parse_exact_length() {
        // The data used here is part from an actual (and confirmed valid)
        // body captured.
        let mut body = Bytes::from([44u8, 1, 0, 0].as_ref());
        let length = parse_u32(&mut body).unwrap();
        assert_eq!(length, 300);
        assert!(body.is_empty());
    }

    #[test]
    fn parse_longer_length() {
        let mut body = Bytes::from([142u8, 3, 0, 0, 123].as_ref());
        let length = parse_u32(&mut body).unwrap();
        assert_eq!(length, 910);
        // We should have left over one byte.
        assert_eq!(body.len(), 1);
    }

    /// The cargo wire format uses little-endian lengths regardless of
    /// the host byte order (issue #65).
    #[test]
    fn parse_u32_is_little_endian() {
        let mut body = Bytes::from([1u8, 0, 0, 0].as_ref());
        assert_eq!(parse_u32(&mut body).unwrap(), 1);
        let mut body = Bytes::from([0u8, 0, 0, 1].as_ref());
        assert_eq!(parse_u32(&mut body).unwrap(), 1 << 24);
        let mut body = Bytes::from(0x1234_5678u32.to_le_bytes().to_vec());
        assert_eq!(parse_u32(&mut body).unwrap(), 0x1234_5678);
    }

    #[test]
    fn crate_path_construction() {
        assert_eq!(&crate_path("r"), Path::new("1"));
        assert_eq!(&crate_path("xy"), Path::new("2"));
        assert_eq!(&crate_path("abc"), Path::new("3/a"));
        assert_eq!(&crate_path("abcd"), Path::new("ab/cd"));
        assert_eq!(&crate_path("ydasdayusiy"), Path::new("yd/as"));
        // Paths are derived from the lowercased name (issue #48).
        assert_eq!(&crate_path("R"), Path::new("1"));
        assert_eq!(&crate_path("Abc"), Path::new("3/a"));
        assert_eq!(&crate_path("MyCrate"), Path::new("my/cr"));
        assert_eq!(index_file_name("MyCrate"), "mycrate");
        assert_eq!(
            crate_file_name("MyCrate", "1.0.0-Beta"),
            "mycrate-1.0.0-Beta.crate"
        );
    }

    #[test]
    fn crate_name_normalization() {
        assert_eq!(normalized_crate_name("Foo_Bar"), "foo_bar");
        assert_eq!(normalized_crate_name("foo-bar"), "foo_bar");
        assert_eq!(
            normalized_crate_name("foo-bar"),
            normalized_crate_name("FOO_BAR")
        );
        assert_ne!(
            normalized_crate_name("foobar"),
            normalized_crate_name("foo_bar")
        );
    }

    #[test]
    fn crate_name_rejects_path_traversal() {
        assert!(!is_valid_crate_name("../../etc/passwd"));
        assert!(!is_valid_crate_name("foo/../bar"));
        assert!(!is_valid_crate_name("foo/bar"));
        assert!(!is_valid_crate_name("foo\\bar"));
        assert!(!is_valid_crate_name(".."));
        assert!(!is_valid_crate_name("."));
        assert!(!is_valid_crate_name(""));
    }

    #[test]
    fn crate_name_accepts_valid_names() {
        assert!(is_valid_crate_name("foo"));
        assert!(is_valid_crate_name("foo-bar"));
        assert!(is_valid_crate_name("foo_bar"));
        assert!(is_valid_crate_name("Foo123"));
    }

    #[test]
    fn crate_name_rejects_too_long() {
        let too_long = "a".repeat(MAX_CRATE_NAME_LEN + 1);
        assert!(!is_valid_crate_name(&too_long));

        let max_len = "a".repeat(MAX_CRATE_NAME_LEN);
        assert!(is_valid_crate_name(&max_len));
    }

    #[test]
    fn crate_version_rejects_path_traversal() {
        assert!(!is_valid_crate_version("../../etc/passwd"));
        assert!(!is_valid_crate_version("1.0.0/../../etc"));
        assert!(!is_valid_crate_version("1.0.0/evil"));
        assert!(!is_valid_crate_version("1.0.0\\evil"));
        assert!(!is_valid_crate_version(".."));
        assert!(!is_valid_crate_version(""));
    }

    #[test]
    fn crate_version_accepts_valid_versions() {
        assert!(is_valid_crate_version("1.0.0"));
        assert!(is_valid_crate_version("1.0.0-alpha.1"));
        assert!(is_valid_crate_version("1.0.0+build.123"));
    }

    #[test]
    fn crate_version_rejects_too_long() {
        let too_long = "1.".to_string() + &"0".repeat(MAX_CRATE_VERSION_LEN);
        assert!(!is_valid_crate_version(&too_long));

        let max_len = "0".repeat(MAX_CRATE_VERSION_LEN);
        assert!(is_valid_crate_version(&max_len));
    }

    fn sample_entry(name: &str, vers: &str, cksum: &str) -> Entry {
        Entry {
            name: name.to_string(),
            vers: vers.to_string(),
            deps: Vec::new(),
            cksum: cksum.to_string(),
            features: BTreeMap::new(),
            yanked: false,
            links: None,
            features2: None,
            v: None,
            rust_version: None,
        }
    }

    fn entries_of(initial: &[Entry]) -> Entries {
        let serialized = initial
            .iter()
            .map(|entry| to_string(entry).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        serialized.try_into().unwrap()
    }

    // Regression tests for issue #35: republishing an already-uploaded
    // (name, vers) must be detected regardless of whether the content
    // (and therefore the checksum) is identical or different, and must
    // not depend on `Entries::insert`'s full-struct equality.

    #[test]
    fn duplicate_detection_flags_identical_reupload() {
        let entries = entries_of(&[sample_entry("foo", "1.0.0", "aaa")]);
        // Same name+vers, same cksum as what's already there.
        assert!(version_already_published(&entries, "foo", "1.0.0"));
    }

    #[test]
    fn duplicate_detection_flags_same_version_different_content() {
        let entries = entries_of(&[sample_entry("foo", "1.0.0", "aaa")]);
        // Same name+vers, but a different cksum (simulating a
        // different-content re-upload under the same version string).
        // Without the fix, `entries.insert(new_entry_with_bbb_cksum)`
        // would return `true` here (the whole `Entry` differs), wrongly
        // treating this as a brand new, distinct entry rather than a
        // republish that must be rejected.
        assert!(version_already_published(&entries, "foo", "1.0.0"));
    }

    #[test]
    fn duplicate_detection_allows_genuinely_new_version() {
        let entries = entries_of(&[sample_entry("foo", "1.0.0", "aaa")]);
        assert!(!version_already_published(&entries, "foo", "2.0.0"));
        assert!(!version_already_published(&entries, "bar", "1.0.0"));
    }

    #[test]
    fn duplicate_entry_is_never_added_to_the_index() {
        // Simulates what `publish_crate` must do: when a (name, vers)
        // already exists, it must bail out via `version_already_published`
        // before ever calling `entries.insert`, so the index never ends
        // up with two divergent `Entry` lines for the same version.
        let mut entries = entries_of(&[sample_entry("foo", "1.0.0", "aaa")]);
        let new_entry = sample_entry("foo", "1.0.0", "bbb");

        assert!(version_already_published(
            &entries,
            &new_entry.name,
            &new_entry.vers
        ));
        // The real handler returns an error at this point and never
        // reaches `insert`; demonstrate that if it incorrectly did,
        // the index would wrongly grow a second entry for the same
        // name+vers, which is exactly the corruption this fix prevents.
        entries.insert(new_entry);
        let matching = entries
            .iter()
            .filter(|e| e.name == "foo" && e.vers == "1.0.0")
            .count();
        assert_eq!(
            matching, 2,
            "sanity check: without the version_already_published guard, \
             a same-version/different-checksum republish does create a \
             second divergent entry -- this is exactly why publish_crate \
             must check version_already_published BEFORE calling insert"
        );
    }

    // Regression tests for issue #43: publishes must be serialized,
    // atomic, and rolled back on failure.

    use std::fs::read_dir;
    use std::fs::read_to_string;

    use git2::Repository;
    use tempfile::tempdir;
    use tempfile::TempDir;

    /// Build a `/api/v1/crates/new` request body for `name`@`vers` with
    /// a valid crate built from `payload` (see [`crate_tarball`]).
    fn publish_body(name: &str, vers: &str, payload: &[u8]) -> Bytes {
        publish_body_with(name, vers, payload, serde_json::json!({}))
    }

    /// Like `publish_body`, but with the fields of the JSON object
    /// `extra` merged into (and overriding) the default metadata.
    fn publish_body_with(
        name: &str,
        vers: &str,
        payload: &[u8],
        extra: serde_json::Value,
    ) -> Bytes {
        let mut metadata = test_support::metadata(name, vers);
        for (key, value) in extra.as_object().unwrap() {
            metadata[key] = value.clone();
        }
        raw_publish_body(&metadata, &crate_tarball(name, vers, payload))
    }

    /// [`super::publish_crate`] with a queue of its own.
    async fn publish_crate(body: Bytes, index: Arc<Index>, crates_folder: &Path) -> Result<()> {
        super::publish_crate(body, index, crates_folder, &PublishQueue::default()).await
    }

    struct Registry {
        _root: TempDir,
        index: Arc<Index>,
        crates: PathBuf,
    }

    impl Registry {
        async fn new() -> Self {
            Self::new_with_root(tempdir().unwrap()).await
        }

        async fn new_with_root(root: TempDir) -> Self {
            let addr: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
            let index = Arc::new(
                Index::new(root.path().join("index"), &addr.into())
                    .await
                    .unwrap(),
            );
            let crates = root.path().join("crates");
            Self {
                _root: root,
                index,
                crates,
            }
        }

        async fn publish(&self, name: &str, vers: &str, data: &[u8]) -> Result<()> {
            publish_crate(
                publish_body(name, vers, data),
                self.index.clone(),
                &self.crates,
            )
            .await
        }

        fn index_file(&self, name: &str) -> PathBuf {
            self.index
                .root()
                .join(crate_path(name))
                .join(index_file_name(name))
        }

        fn crate_file(&self, name: &str, vers: &str) -> PathBuf {
            self.crates
                .join(crate_path(name))
                .join(crate_file_name(name, vers))
        }

        fn versions(&self, name: &str) -> Vec<String> {
            let entries: Entries = read_to_string(self.index_file(name))
                .unwrap()
                .try_into()
                .unwrap();
            let mut versions = entries.iter().map(|e| e.vers.clone()).collect::<Vec<_>>();
            versions.sort();
            versions
        }

        fn head(&self) -> git2::Oid {
            Repository::open(self.index.root())
                .unwrap()
                .head()
                .unwrap()
                .target()
                .unwrap()
        }

        /// Contents of `path` (relative to the index root) in the `HEAD`
        /// commit, if present.
        fn committed(&self, path: &Path) -> Option<String> {
            let repo = Repository::open(self.index.root()).unwrap();
            let tree = repo.head().unwrap().peel_to_tree().unwrap();
            let entry = tree.get_path(path).ok()?;
            let blob = repo.find_blob(entry.id()).unwrap();
            Some(String::from_utf8(blob.content().to_vec()).unwrap())
        }

        /// Names of all files in `dir` (empty if it does not exist).
        fn files_in(dir: &Path) -> Vec<String> {
            let mut names = read_dir(dir)
                .map(|it| {
                    it.map(|e| e.unwrap().file_name().into_string().unwrap())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            names.sort();
            names
        }
    }

    // Regression tests for issue #51: `v`, `features2` and `rust_version`
    // from the publish metadata must make it into the index entry.

    /// Parse every line of `name`'s index file as raw JSON.
    fn index_line_json(registry: &Registry, name: &str) -> Vec<serde_json::Value> {
        read_to_string(registry.index_file(name))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn namespaced_features_and_rust_version_are_indexed() {
        let registry = Registry::new().await;
        let body = publish_body_with(
            "nsfeat",
            "1.0.0",
            b"data",
            serde_json::json!({
                "features": {
                    "default": ["std"],
                    "std": [],
                    "serde": ["dep:serde"],
                    "weak": ["tokio?/rt", "std"],
                },
                "rust_version": "1.70",
            }),
        );
        publish_crate(body, registry.index.clone(), &registry.crates)
            .await
            .unwrap();

        let lines = index_line_json(&registry, "nsfeat");
        assert_eq!(lines.len(), 1);
        let line = &lines[0];
        assert_eq!(line["v"], serde_json::json!(2));
        assert_eq!(line["rust_version"], serde_json::json!("1.70"));
        assert_eq!(
            line["features"],
            serde_json::json!({"default": ["std"], "std": []})
        );
        assert_eq!(
            line["features2"],
            serde_json::json!({"serde": ["dep:serde"], "weak": ["tokio?/rt", "std"]})
        );

        // The typed view agrees and the committed file matches.
        let entries: Entries = read_to_string(registry.index_file("nsfeat"))
            .unwrap()
            .try_into()
            .unwrap();
        let entry = entries.iter().next().unwrap();
        assert_eq!(entry.v, Some(2));
        assert_eq!(entry.rust_version.as_deref(), Some("1.70"));
        assert!(entry.features2.as_ref().unwrap().contains_key("serde"));
        assert_eq!(
            registry
                .committed(&crate_path("nsfeat").join("nsfeat"))
                .unwrap(),
            read_to_string(registry.index_file("nsfeat")).unwrap()
        );

        // Republishing the same version is still rejected.
        let body = publish_body_with(
            "nsfeat",
            "1.0.0",
            b"other data",
            serde_json::json!({"features": {"serde": ["dep:serde"]}, "rust_version": "1.70"}),
        );
        let err = publish_crate(body, registry.index.clone(), &registry.crates)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "crate version 1.0.0 of crate nsfeat is already uploaded"
        );
        assert_eq!(registry.versions("nsfeat"), vec!["1.0.0".to_string()]);
    }

    #[tokio::test]
    async fn plain_features_stay_v1_without_new_fields() {
        let registry = Registry::new().await;
        let body = publish_body_with(
            "plainfeat",
            "1.0.0",
            b"data",
            serde_json::json!({
                "features": {"default": ["std"], "std": [], "derive": ["serde/derive"]},
                "rust_version": null,
            }),
        );
        publish_crate(body, registry.index.clone(), &registry.crates)
            .await
            .unwrap();

        let line = &index_line_json(&registry, "plainfeat")[0];
        let object = line.as_object().unwrap();
        assert!(!object.contains_key("v"));
        assert!(!object.contains_key("features2"));
        assert!(!object.contains_key("rust_version"));
        assert_eq!(
            line["features"],
            serde_json::json!({"default": ["std"], "std": [], "derive": ["serde/derive"]})
        );
    }

    #[tokio::test]
    async fn rust_version_alone_is_recorded_without_v2() {
        let registry = Registry::new().await;
        let body = publish_body_with(
            "msrvonly",
            "0.1.0",
            b"data",
            serde_json::json!({"rust_version": "1.56.1"}),
        );
        publish_crate(body, registry.index.clone(), &registry.crates)
            .await
            .unwrap();

        let line = &index_line_json(&registry, "msrvonly")[0];
        assert_eq!(line["rust_version"], serde_json::json!("1.56.1"));
        assert!(!line.as_object().unwrap().contains_key("v"));
        assert!(!line.as_object().unwrap().contains_key("features2"));
    }

    #[tokio::test]
    async fn empty_rust_version_is_not_recorded() {
        let registry = Registry::new().await;
        let body = publish_body_with(
            "emptymsrv",
            "0.1.0",
            b"data",
            serde_json::json!({"rust_version": "  "}),
        );
        publish_crate(body, registry.index.clone(), &registry.crates)
            .await
            .unwrap();

        let line = &index_line_json(&registry, "emptymsrv")[0];
        assert!(!line.as_object().unwrap().contains_key("rust_version"));
    }

    #[tokio::test]
    async fn legacy_index_lines_still_load_and_accept_new_versions() {
        let registry = Registry::new().await;
        registry.publish("legacy", "1.0.0", b"v1").await.unwrap();

        // Rewrite the index file as an older registry version would have
        // written it: no `v`, `features2` or `rust_version` keys at all.
        let legacy_line = r#"{"name":"legacy","vers":"1.0.0","deps":[],"cksum":"abc","features":{},"yanked":false,"links":null}"#;
        std::fs::write(registry.index_file("legacy"), legacy_line).unwrap();

        // Duplicate detection still works against the legacy line.
        let err = registry
            .publish("legacy", "1.0.0", b"v1")
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "crate version 1.0.0 of crate legacy is already uploaded"
        );

        let body = publish_body_with(
            "legacy",
            "2.0.0",
            b"v2",
            serde_json::json!({"features": {"x": ["dep:x"]}, "rust_version": "1.80"}),
        );
        publish_crate(body, registry.index.clone(), &registry.crates)
            .await
            .unwrap();
        assert_eq!(
            registry.versions("legacy"),
            vec!["1.0.0".to_string(), "2.0.0".to_string()]
        );
        let contents = read_to_string(registry.index_file("legacy")).unwrap();
        assert!(
            contents.lines().any(|line| line == legacy_line),
            "legacy line must be preserved byte-for-byte: {contents}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_publishes_of_different_versions_are_all_kept() {
        const N: usize = 16;
        let registry = Arc::new(Registry::new().await);

        let tasks = (0..N)
            .map(|i| {
                let registry = registry.clone();
                tokio::spawn(async move {
                    let vers = format!("1.0.{}", i);
                    let data = format!("crate data {}", i);
                    registry.publish("racy", &vers, data.as_bytes()).await
                })
            })
            .collect::<Vec<_>>();
        for task in tasks {
            task.await.unwrap().unwrap();
        }

        let mut expected = (0..N).map(|i| format!("1.0.{}", i)).collect::<Vec<_>>();
        expected.sort();
        assert_eq!(registry.versions("racy"), expected);

        for i in 0..N {
            let vers = format!("1.0.{}", i);
            let data = std::fs::read(registry.crate_file("racy", &vers)).unwrap();
            assert_eq!(
                data,
                crate_tarball("racy", &vers, format!("crate data {}", i).as_bytes())
            );
        }

        // The committed index file must match the working copy.
        let committed = registry
            .committed(&crate_path("racy").join("racy"))
            .unwrap();
        assert_eq!(
            committed,
            read_to_string(registry.index_file("racy")).unwrap()
        );
    }

    /// Yanks racing with publishes of the same crate must not lose
    /// either update (issue #53): yanks and publishes share the index's
    /// publish lock.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_yank_and_publish_keep_both_updates() {
        const N: usize = 8;
        let registry = Arc::new(Registry::new().await);
        for i in 0..N {
            registry
                .publish("racy", &format!("0.0.{}", i), b"old")
                .await
                .unwrap();
        }

        let mut tasks = Vec::new();
        for i in 0..N {
            let registry2 = registry.clone();
            tasks.push(tokio::spawn(async move {
                registry2
                    .publish("racy", &format!("1.0.{}", i), b"new")
                    .await
            }));
            tasks.push(tokio::spawn(crate::yank::set_yanked(
                registry.index.clone(),
                "racy".to_string(),
                format!("0.0.{}", i),
                true,
            )));
        }
        for task in tasks {
            task.await.unwrap().unwrap();
        }

        let entries: Entries = read_to_string(registry.index_file("racy"))
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(entries.len(), 2 * N);
        for entry in entries.iter() {
            assert_eq!(entry.yanked, entry.vers.starts_with("0.0."), "{:?}", entry);
        }
        let committed = registry
            .committed(&crate_path("racy").join("racy"))
            .unwrap();
        assert_eq!(
            committed,
            read_to_string(registry.index_file("racy")).unwrap()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_publishes_of_same_version_admit_exactly_one() {
        const N: usize = 16;
        let registry = Arc::new(Registry::new().await);

        let tasks = (0..N)
            .map(|i| {
                let registry = registry.clone();
                tokio::spawn(async move {
                    let data = format!("crate data {}", i);
                    (i, registry.publish("dup", "1.0.0", data.as_bytes()).await)
                })
            })
            .collect::<Vec<_>>();

        let mut winners = Vec::new();
        for task in tasks {
            let (i, result) = task.await.unwrap();
            match result {
                Ok(()) => winners.push(i),
                Err(err) => assert_eq!(
                    err.to_string(),
                    "crate version 1.0.0 of crate dup is already uploaded"
                ),
            }
        }
        assert_eq!(winners.len(), 1, "exactly one publish must succeed");

        assert_eq!(registry.versions("dup"), vec!["1.0.0".to_string()]);
        let data = std::fs::read(registry.crate_file("dup", "1.0.0")).unwrap();
        assert_eq!(
            data,
            crate_tarball(
                "dup",
                "1.0.0",
                format!("crate data {}", winners[0]).as_bytes()
            )
        );
    }

    #[tokio::test]
    async fn failed_crate_write_leaves_index_and_crate_dir_unchanged() {
        let registry = Registry::new().await;
        registry.publish("broken", "1.0.0", b"v1").await.unwrap();

        let index_before = read_to_string(registry.index_file("broken")).unwrap();
        let head_before = registry.head();
        let crate_dir = registry.crates.join(crate_path("broken"));

        // Make the final rename of the crate file fail by occupying its
        // path with a directory.
        let blocker = registry.crate_file("broken", "2.0.0");
        std::fs::create_dir(&blocker).unwrap();
        let files_before = Registry::files_in(&crate_dir);

        let err = registry
            .publish("broken", "2.0.0", b"v2")
            .await
            .unwrap_err();
        assert!(
            format!("{:#}", err).contains("failed to write crate file"),
            "{:#}",
            err
        );

        assert_eq!(
            read_to_string(registry.index_file("broken")).unwrap(),
            index_before
        );
        assert_eq!(registry.head(), head_before);
        // No temporary or partial files left behind.
        assert_eq!(Registry::files_in(&crate_dir), files_before);
        let meta_dir = registry.index.root().join(crate_path("broken"));
        assert_eq!(Registry::files_in(&meta_dir), vec!["broken".to_string()]);
    }

    #[tokio::test]
    async fn failed_commit_rolls_back_index_and_crate_file() {
        let registry = Registry::new().await;
        registry
            .publish("commitfail", "1.0.0", b"v1")
            .await
            .unwrap();

        let index_before = read_to_string(registry.index_file("commitfail")).unwrap();
        let head_before = registry.head();
        let crate_dir = registry.crates.join(crate_path("commitfail"));
        let files_before = Registry::files_in(&crate_dir);

        // A stale lock file makes writing the git index (and so the
        // commit) fail.
        let lock = registry.index.root().join(".git").join("index.lock");
        std::fs::write(&lock, b"").unwrap();

        let err = registry
            .publish("commitfail", "2.0.0", b"v2")
            .await
            .unwrap_err();
        assert!(
            format!("{:#}", err).contains("commit to git repository"),
            "{:#}",
            err
        );

        assert_eq!(
            read_to_string(registry.index_file("commitfail")).unwrap(),
            index_before
        );
        assert_eq!(registry.head(), head_before);
        assert_eq!(Registry::files_in(&crate_dir), files_before);
        assert!(!registry.crate_file("commitfail", "2.0.0").exists());

        // Same for a brand new crate: its index file must disappear again.
        let err = registry.publish("fresh", "0.1.0", b"x").await.unwrap_err();
        assert!(format!("{:#}", err).contains("commit to git repository"));
        assert!(!registry.index_file("fresh").exists());
        assert!(!registry.crate_file("fresh", "0.1.0").exists());
        // The directories created for it are cleaned up as well.
        assert!(!registry.index.root().join("fr").exists());
        assert!(!registry.crates.join("fr").exists());

        // Once the failure is gone, the failed staging must not leak into
        // the next commit, and the version can be published again.
        std::fs::remove_file(&lock).unwrap();
        registry.publish("other", "1.0.0", b"o").await.unwrap();
        assert_eq!(
            registry.committed(&crate_path("commitfail").join("commitfail")),
            Some(index_before)
        );
        assert_eq!(registry.committed(&crate_path("fresh").join("fresh")), None);

        registry
            .publish("commitfail", "2.0.0", b"v2")
            .await
            .unwrap();
        assert_eq!(
            registry.versions("commitfail"),
            vec!["1.0.0".to_string(), "2.0.0".to_string()]
        );
        assert_eq!(
            std::fs::read(registry.crate_file("commitfail", "2.0.0")).unwrap(),
            crate_tarball("commitfail", "2.0.0", b"v2")
        );
    }

    // Regression tests for issue #48: index/crate paths use the
    // lowercased name, and look-alike names are rejected.

    #[tokio::test]
    async fn mixed_case_crate_is_stored_at_lowercase_path() {
        let registry = Registry::new().await;
        registry.publish("MyCrate", "1.0.0", b"v1").await.unwrap();

        let index_file = registry.index.root().join("my/cr/mycrate");
        assert!(index_file.is_file());
        assert!(!registry.index.root().join("My").exists());
        assert_eq!(registry.index_file("MyCrate"), index_file);
        // The entry keeps the crate's original spelling.
        let entries = read_entries(&index_file).unwrap();
        assert_eq!(entries.iter().next().unwrap().name, "MyCrate");
        assert_eq!(
            registry.committed(Path::new("my/cr/mycrate")),
            Some(read_to_string(&index_file).unwrap())
        );
        assert_eq!(
            std::fs::read(registry.crates.join("my/cr/mycrate-1.0.0.crate")).unwrap(),
            crate_tarball("MyCrate", "1.0.0", b"v1")
        );
        assert!(!registry.crates.join("My").exists());

        // Publishing a new version under the exact same spelling works.
        registry.publish("MyCrate", "1.1.0", b"v2").await.unwrap();
        assert_eq!(
            registry.versions("MyCrate"),
            vec!["1.0.0".to_string(), "1.1.0".to_string()]
        );
    }

    #[tokio::test]
    async fn look_alike_crate_names_are_rejected() {
        let registry = Registry::new().await;
        registry.publish("MyCrate", "1.0.0", b"a").await.unwrap();
        registry.publish("foo-bar", "1.0.0", b"b").await.unwrap();
        // `-`/`_` within the first four characters changes the index
        // directory, which must not hide a collision.
        registry.publish("a-bcd", "1.0.0", b"c").await.unwrap();
        // Short names live in fixed directories.
        registry.publish("x-y", "1.0.0", b"s").await.unwrap();
        registry.publish("Zz", "1.0.0", b"t").await.unwrap();

        let head_before = registry.head();
        for (name, existing) in [
            ("mycrate", "MyCrate"),
            ("MYCRATE", "MyCrate"),
            ("foo_bar", "foo-bar"),
            ("Foo_Bar", "foo-bar"),
            ("FOO-BAR", "foo-bar"),
            ("a_bcd", "a-bcd"),
            ("A_BCD", "a-bcd"),
            ("x_y", "x-y"),
            ("X-Y", "x-y"),
            ("zz", "Zz"),
        ] {
            let err = registry.publish(name, "2.0.0", b"x").await.unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "crate name '{}' conflicts with existing crate '{}': crate names are \
                     compared case-insensitively and with '-' and '_' treated as equal; \
                     publish under the existing name (or ask the registry administrator to \
                     resolve the conflict)",
                    name, existing
                ),
            );
        }
        assert_eq!(registry.head(), head_before);
        assert_eq!(
            Registry::files_in(&registry.index.root().join("fo/o_")),
            Vec::<String>::new()
        );
        assert_eq!(
            Registry::files_in(&registry.index.root().join("my/cr")),
            vec!["mycrate".to_string()]
        );
        assert_eq!(registry.versions("MyCrate"), vec!["1.0.0".to_string()]);

        // Unrelated names sharing a directory are still fine.
        registry.publish("foo-baz", "1.0.0", b"d").await.unwrap();
        registry.publish("foobar", "1.0.0", b"e").await.unwrap();
    }

    #[tokio::test]
    async fn legacy_mixed_case_paths_are_migrated() {
        let registry = Registry::new().await;
        let root = registry.index.root().to_path_buf();

        // Lay out files the way pre-#48 versions did.
        let entry = |vers: &str| to_string(&sample_entry("MyCrate", vers, "abc")).unwrap();
        std::fs::create_dir_all(root.join("My/Cr")).unwrap();
        std::fs::write(
            root.join("My/Cr/MyCrate"),
            format!("{}\n{}", entry("1.0.0"), entry("1.1.0")),
        )
        .unwrap();
        std::fs::create_dir_all(root.join("3/A")).unwrap();
        std::fs::write(
            root.join("3/A/Abc"),
            to_string(&sample_entry("Abc", "0.1.0", "def")).unwrap(),
        )
        .unwrap();
        registry
            .index
            .add_and_commit(vec!["My/Cr/MyCrate", "3/A/Abc"], "legacy")
            .await
            .unwrap();
        std::fs::create_dir_all(registry.crates.join("My/Cr")).unwrap();
        std::fs::write(registry.crates.join("My/Cr/MyCrate-1.0.0.crate"), b"one").unwrap();
        std::fs::write(registry.crates.join("My/Cr/MyCrate-1.1.0.crate"), b"two").unwrap();
        std::fs::create_dir_all(registry.crates.join("3/A")).unwrap();
        std::fs::write(registry.crates.join("3/A/Abc-0.1.0.crate"), b"abc").unwrap();
        // An already lowercase crate is left alone.
        registry.publish("plain", "1.0.0", b"p").await.unwrap();
        let plain_before = registry.committed(Path::new("pl/ai/plain"));

        migrate_legacy_paths(&registry.index, &registry.crates)
            .await
            .unwrap();

        assert!(root.join("my/cr/mycrate").is_file());
        assert!(root.join("3/a/abc").is_file());
        assert!(!root.join("My").exists());
        assert!(!root.join("3/A").exists());
        assert_eq!(
            registry.versions("MyCrate"),
            vec!["1.0.0".to_string(), "1.1.0".to_string()]
        );
        assert_eq!(
            std::fs::read(registry.crate_file("MyCrate", "1.0.0")).unwrap(),
            b"one"
        );
        assert_eq!(
            std::fs::read(registry.crate_file("MyCrate", "1.1.0")).unwrap(),
            b"two"
        );
        assert_eq!(
            std::fs::read(registry.crates.join("3/a/abc-0.1.0.crate")).unwrap(),
            b"abc"
        );
        assert!(!registry.crates.join("My").exists());
        assert!(!registry.crates.join("3/A").exists());

        // The move is committed: old paths gone, new ones present.
        assert_eq!(registry.committed(Path::new("My/Cr/MyCrate")), None);
        assert_eq!(registry.committed(Path::new("3/A/Abc")), None);
        assert_eq!(
            registry.committed(Path::new("my/cr/mycrate")),
            Some(read_to_string(root.join("my/cr/mycrate")).unwrap())
        );
        assert!(registry.committed(Path::new("3/a/abc")).is_some());
        assert_eq!(registry.committed(Path::new("pl/ai/plain")), plain_before);
        let repo = Repository::open(&root).unwrap();
        let statuses = repo
            .statuses(Some(git2::StatusOptions::new().include_untracked(true)))
            .unwrap();
        assert_eq!(statuses.len(), 0, "working tree not clean after migration");

        // Running it again is a no-op.
        let head = registry.head();
        migrate_legacy_paths(&registry.index, &registry.crates)
            .await
            .unwrap();
        assert_eq!(registry.head(), head);

        // And the migrated crate is now protected against look-alikes and
        // can get new versions.
        assert!(registry.publish("mycrate", "2.0.0", b"x").await.is_err());
        registry
            .publish("MyCrate", "2.0.0", b"three")
            .await
            .unwrap();
    }

    /// A migration whose files were moved but never committed (crash or
    /// failed commit) is completed on the next run.
    #[tokio::test]
    async fn interrupted_migration_is_committed_on_next_run() {
        let registry = Registry::new().await;
        let root = registry.index.root().to_path_buf();

        std::fs::create_dir_all(root.join("My/Cr")).unwrap();
        std::fs::write(
            root.join("My/Cr/MyCrate"),
            to_string(&sample_entry("MyCrate", "1.0.0", "abc")).unwrap(),
        )
        .unwrap();
        registry
            .index
            .add_and_commit(vec!["My/Cr/MyCrate"], "legacy")
            .await
            .unwrap();
        // Simulate the rename having happened without the commit.
        std::fs::create_dir_all(root.join("my/cr")).unwrap();
        std::fs::rename(root.join("My/Cr/MyCrate"), root.join("my/cr/mycrate")).unwrap();
        remove_empty_dirs(&root.join("My/Cr"), &root);

        migrate_legacy_paths(&registry.index, &registry.crates)
            .await
            .unwrap();

        assert_eq!(registry.committed(Path::new("My/Cr/MyCrate")), None);
        assert_eq!(
            registry.committed(Path::new("my/cr/mycrate")),
            Some(read_to_string(root.join("my/cr/mycrate")).unwrap())
        );
        let repo = Repository::open(&root).unwrap();
        let statuses = repo
            .statuses(Some(git2::StatusOptions::new().include_untracked(true)))
            .unwrap();
        assert_eq!(statuses.len(), 0, "working tree not clean after migration");
    }

    /// Environment variable naming a directory on a case-insensitive file
    /// system to run the case-insensitive migration tests in (CI mounts
    /// one; see the workflow). Without it, the tests run in the default
    /// temporary directory if that happens to be case-insensitive (macOS,
    /// Windows) and are skipped otherwise.
    const CASE_INSENSITIVE_TMPDIR: &str = "CRATES_REGISTRY_CASE_INSENSITIVE_TMPDIR";

    /// Whether `dir` is on a case-insensitive file system.
    fn is_case_insensitive(dir: &Path) -> bool {
        let probe = tempfile::Builder::new()
            .prefix("CaseProbe")
            .tempfile_in(dir)
            .unwrap();
        let name = probe.path().file_name().unwrap().to_str().unwrap();
        dir.join(name.to_ascii_lowercase()).exists()
    }

    /// A temporary directory on a case-insensitive file system, if one is
    /// available (see [`CASE_INSENSITIVE_TMPDIR`]).
    fn case_insensitive_tempdir() -> Option<TempDir> {
        if let Some(dir) = std::env::var_os(CASE_INSENSITIVE_TMPDIR) {
            let root = tempfile::tempdir_in(&dir).unwrap();
            assert!(
                is_case_insensitive(root.path()),
                "{CASE_INSENSITIVE_TMPDIR}={} is not case-insensitive",
                Path::new(&dir).display()
            );
            return Some(root);
        }
        let root = tempdir().unwrap();
        if is_case_insensitive(root.path()) {
            Some(root)
        } else {
            eprintln!("skipping: no case-insensitive file system (set {CASE_INSENSITIVE_TMPDIR})");
            None
        }
    }

    /// Paths of all entries in the `HEAD` tree of the repository at `root`.
    fn committed_paths(root: &Path) -> Vec<String> {
        let repo = Repository::open(root).unwrap();
        let tree = repo.head().unwrap().peel_to_tree().unwrap();
        let mut paths = Vec::new();
        tree.walk(git2::TreeWalkMode::PreOrder, |dir, entry| {
            if entry.kind() == Some(git2::ObjectType::Blob) {
                paths.push(format!("{dir}{}", entry.name().unwrap()));
            }
            git2::TreeWalkResult::Ok
        })
        .unwrap();
        paths.sort();
        paths
    }

    /// On a case-insensitive file system (macOS/Windows hosts), the legacy
    /// path and the lowercase path are the same file, so a plain rename is
    /// a no-op. The migration must still rename the file (and its
    /// directories) on disk and move it in git, or the git index keeps
    /// serving `My/Cr/MyCrate`, which cargo never requests (issue #50).
    #[tokio::test]
    async fn legacy_paths_are_migrated_on_case_insensitive_fs() {
        let Some(root) = case_insensitive_tempdir() else {
            return;
        };
        let registry = Registry::new_with_root(root).await;
        let root = registry.index.root().to_path_buf();

        let legacy_index = to_string(&sample_entry("MyCrate", "1.0.0", "abc")).unwrap();
        std::fs::create_dir_all(root.join("My/Cr")).unwrap();
        std::fs::write(root.join("My/Cr/MyCrate"), &legacy_index).unwrap();
        std::fs::create_dir_all(root.join("3/A")).unwrap();
        std::fs::write(
            root.join("3/A/Abc"),
            to_string(&sample_entry("Abc", "0.1.0", "def")).unwrap(),
        )
        .unwrap();
        registry
            .index
            .add_and_commit(vec!["My/Cr/MyCrate", "3/A/Abc"], "legacy")
            .await
            .unwrap();
        std::fs::create_dir_all(registry.crates.join("My/Cr")).unwrap();
        std::fs::write(registry.crates.join("My/Cr/MyCrate-1.0.0.crate"), b"one").unwrap();
        registry.publish("plain", "1.0.0", b"p").await.unwrap();

        migrate_legacy_paths(&registry.index, &registry.crates)
            .await
            .unwrap();

        // Git serves the lowercase paths only, with the legacy content.
        assert_eq!(
            committed_paths(&root),
            vec!["3/a/abc", "config.json", "my/cr/mycrate", "pl/ai/plain"]
        );
        assert_eq!(
            registry.committed(Path::new("my/cr/mycrate")),
            Some(legacy_index.clone())
        );
        // The names on disk are lowercase too (packs copy them verbatim).
        assert_eq!(Registry::files_in(&root.join("my")), vec!["cr"]);
        assert_eq!(Registry::files_in(&root.join("my/cr")), vec!["mycrate"]);
        assert_eq!(Registry::files_in(&root.join("3")), vec!["a"]);
        assert_eq!(Registry::files_in(&root.join("3/a")), vec!["abc"]);
        assert!(Registry::files_in(&root).contains(&"my".to_string()));
        assert!(!Registry::files_in(&root).contains(&"My".to_string()));
        assert_eq!(
            Registry::files_in(&registry.crates.join("my/cr")),
            vec!["mycrate-1.0.0.crate"]
        );
        assert!(!Registry::files_in(&registry.crates).contains(&"My".to_string()));
        assert_eq!(
            std::fs::read(registry.crate_file("MyCrate", "1.0.0")).unwrap(),
            b"one"
        );
        let repo = Repository::open(&root).unwrap();
        let statuses = repo
            .statuses(Some(git2::StatusOptions::new().include_untracked(true)))
            .unwrap();
        assert_eq!(statuses.len(), 0, "working tree not clean after migration");

        // Idempotent.
        let head = registry.head();
        migrate_legacy_paths(&registry.index, &registry.crates)
            .await
            .unwrap();
        assert_eq!(registry.head(), head);

        // New versions land in the (single) lowercase git entry.
        registry.publish("MyCrate", "2.0.0", b"two").await.unwrap();
        assert_eq!(
            committed_paths(&root),
            vec!["3/a/abc", "config.json", "my/cr/mycrate", "pl/ai/plain"]
        );
        assert_eq!(
            registry.versions("MyCrate"),
            vec!["1.0.0".to_string(), "2.0.0".to_string()]
        );
    }

    /// Renaming a legacy directory on a case-insensitive file system also
    /// renames everything else in it. Committed siblings the migration
    /// does not move itself (a mixed-case crate published there after
    /// #48, an unparsable file) must follow in git, or with
    /// `core.ignorecase` git keeps the old directory spelling for the
    /// moved crate as well (issue #50 review).
    #[tokio::test]
    async fn case_only_migration_moves_siblings_in_git() {
        let Some(root) = case_insensitive_tempdir() else {
            return;
        };
        let registry = Registry::new_with_root(root).await;
        let root = registry.index.root().to_path_buf();

        let legacy_index = to_string(&sample_entry("MyCrate", "1.0.0", "abc")).unwrap();
        let sibling_index = to_string(&sample_entry("MyCrX", "1.0.0", "def")).unwrap();
        std::fs::create_dir_all(root.join("My/Cr")).unwrap();
        std::fs::write(root.join("My/Cr/MyCrate"), &legacy_index).unwrap();
        std::fs::write(root.join("My/Cr/mycrx"), &sibling_index).unwrap();
        std::fs::write(root.join("My/Cr/MyJunk"), "not an index file").unwrap();
        registry
            .index
            .add_and_commit(
                vec!["My/Cr/MyCrate", "My/Cr/mycrx", "My/Cr/MyJunk"],
                "legacy",
            )
            .await
            .unwrap();

        migrate_legacy_paths(&registry.index, &registry.crates)
            .await
            .unwrap();

        assert_eq!(
            committed_paths(&root),
            vec![
                "config.json",
                "my/cr/MyJunk",
                "my/cr/mycrate",
                "my/cr/mycrx"
            ]
        );
        assert_eq!(
            registry.committed(Path::new("my/cr/mycrate")),
            Some(legacy_index)
        );
        assert_eq!(
            registry.committed(Path::new("my/cr/mycrx")),
            Some(sibling_index)
        );
        let repo = Repository::open(&root).unwrap();
        let statuses = repo
            .statuses(Some(git2::StatusOptions::new().include_untracked(true)))
            .unwrap();
        assert_eq!(statuses.len(), 0, "working tree not clean after migration");

        let head = registry.head();
        migrate_legacy_paths(&registry.index, &registry.crates)
            .await
            .unwrap();
        assert_eq!(registry.head(), head);
    }

    /// Commit `files` (path, content) to the index repository at `root`
    /// as given, bypassing the working tree and `core.ignorecase`, so that
    /// case-variant paths can be committed side by side.
    fn commit_raw_entries(root: &Path, files: &[(&str, &str)]) {
        let repo = Repository::open(root).unwrap();
        let ignorecase = repo.config().unwrap().get_bool("core.ignorecase");
        repo.config()
            .unwrap()
            .set_bool("core.ignorecase", false)
            .unwrap();
        let repo = Repository::open(root).unwrap();
        let mut index = repo.index().unwrap();
        for (path, content) in files {
            let entry = git2::IndexEntry {
                ctime: git2::IndexTime::new(0, 0),
                mtime: git2::IndexTime::new(0, 0),
                dev: 0,
                ino: 0,
                mode: 0o100644,
                uid: 0,
                gid: 0,
                file_size: content.len() as u32,
                id: git2::Oid::ZERO_SHA1,
                flags: 0,
                flags_extended: 0,
                path: path.as_bytes().to_vec(),
            };
            index.add_frombuffer(&entry, content.as_bytes()).unwrap();
        }
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let signature = git2::Signature::now("test", "test@test").unwrap();
        let parent = repo.head().unwrap().peel_to_commit().unwrap();
        repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            "raw",
            &tree,
            &[&parent],
        )
        .unwrap();
        if let Ok(ignorecase) = ignorecase {
            repo.config()
                .unwrap()
                .set_bool("core.ignorecase", ignorecase)
                .unwrap();
        }
    }

    /// Case-variant duplicates committed before #48 (`My/Cr/MyCrate` and
    /// `my/cr/mycrate`, e.g. from a case-sensitive host) can't both exist
    /// on a case-insensitive file system. Whichever one is on disk, the
    /// migration must not commit a move that deletes or overwrites the
    /// other crate in the served index (issue #50 review).
    #[tokio::test]
    async fn committed_case_variant_duplicates_are_left_alone() {
        for on_disk in ["My/Cr/MyCrate", "my/cr/mycrate"] {
            let Some(root) = case_insensitive_tempdir() else {
                return;
            };
            let registry = Registry::new_with_root(root).await;
            let root = registry.index.root().to_path_buf();

            let upper = to_string(&sample_entry("MyCrate", "1.0.0", "abc")).unwrap();
            let lower = to_string(&sample_entry("mycrate", "2.0.0", "def")).unwrap();
            commit_raw_entries(
                &root,
                &[("My/Cr/MyCrate", &upper), ("my/cr/mycrate", &lower)],
            );
            let content = if on_disk == "My/Cr/MyCrate" {
                &upper
            } else {
                &lower
            };
            let path = root.join(on_disk);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
            let head = registry.head();

            // A fresh handle, as on startup, so it sees the raw commit.
            let index = Index::open_without_config(&root).await.unwrap();
            migrate_legacy_paths(&index, &registry.crates)
                .await
                .unwrap();

            assert_eq!(registry.head(), head, "{on_disk}");
            assert_eq!(
                registry.committed(Path::new("My/Cr/MyCrate")),
                Some(upper.clone()),
                "{on_disk}"
            );
            assert_eq!(
                registry.committed(Path::new("my/cr/mycrate")),
                Some(lower.clone()),
                "{on_disk}"
            );
            assert_eq!(&read_to_string(&path).unwrap(), content, "{on_disk}");
        }
    }

    /// The committed spelling of a legacy index file may differ from the
    /// one on disk (e.g. a publish after #48 on a case-insensitive file
    /// system replaced `My/Cr/MyCrate` by a file named `mycrate`, while
    /// git kept the old entry). That is the same crate, not a conflict.
    #[tokio::test]
    async fn legacy_file_respelled_on_disk_is_migrated() {
        let Some(root) = case_insensitive_tempdir() else {
            return;
        };
        let registry = Registry::new_with_root(root).await;
        let root = registry.index.root().to_path_buf();

        let legacy_index = to_string(&sample_entry("MyCrate", "1.0.0", "abc")).unwrap();
        std::fs::create_dir_all(root.join("My/Cr")).unwrap();
        std::fs::write(root.join("My/Cr/MyCrate"), &legacy_index).unwrap();
        registry
            .index
            .add_and_commit(vec!["My/Cr/MyCrate"], "legacy")
            .await
            .unwrap();
        rename_case(&root, Path::new("My/Cr/mycrate")).unwrap();
        assert_eq!(Registry::files_in(&root.join("My/Cr")), vec!["mycrate"]);

        migrate_legacy_paths(&registry.index, &registry.crates)
            .await
            .unwrap();

        assert_eq!(committed_paths(&root), vec!["config.json", "my/cr/mycrate"]);
        assert_eq!(
            registry.committed(Path::new("my/cr/mycrate")),
            Some(legacy_index)
        );
        assert_eq!(Registry::files_in(&root.join("my/cr")), vec!["mycrate"]);
        assert!(!Registry::files_in(&root).contains(&"My".to_string()));
    }

    /// A case-only migration whose renames happened on disk but whose
    /// commit did not (crash or failed commit) is committed on the next
    /// run, even though the old path still resolves on a case-insensitive
    /// file system (issue #50).
    #[tokio::test]
    async fn interrupted_case_only_migration_is_committed_on_next_run() {
        let Some(root) = case_insensitive_tempdir() else {
            return;
        };
        let registry = Registry::new_with_root(root).await;
        let root = registry.index.root().to_path_buf();

        let legacy_index = to_string(&sample_entry("MyCrate", "1.0.0", "abc")).unwrap();
        std::fs::create_dir_all(root.join("My/Cr")).unwrap();
        std::fs::write(root.join("My/Cr/MyCrate"), &legacy_index).unwrap();
        registry
            .index
            .add_and_commit(vec!["My/Cr/MyCrate"], "legacy")
            .await
            .unwrap();
        // Simulate the on-disk rename having happened without the commit.
        rename_case(&root, Path::new("my/cr/mycrate")).unwrap();
        assert_eq!(committed_paths(&root), vec!["My/Cr/MyCrate", "config.json"]);

        migrate_legacy_paths(&registry.index, &registry.crates)
            .await
            .unwrap();

        assert_eq!(committed_paths(&root), vec!["config.json", "my/cr/mycrate"]);
        assert_eq!(
            registry.committed(Path::new("my/cr/mycrate")),
            Some(legacy_index)
        );
        let repo = Repository::open(&root).unwrap();
        let statuses = repo
            .statuses(Some(git2::StatusOptions::new().include_untracked(true)))
            .unwrap();
        assert_eq!(statuses.len(), 0, "working tree not clean after migration");
    }

    /// A case-only rename goes through a temporary dot-name, which the
    /// migration skips. If it was interrupted between its two steps, the
    /// next run must complete it instead of leaving the crate hidden
    /// (and its deletion committed).
    #[tokio::test]
    async fn interrupted_case_rename_is_completed_on_next_run() {
        let Some(root) = case_insensitive_tempdir() else {
            return;
        };
        let registry = Registry::new_with_root(root).await;
        let root = registry.index.root().to_path_buf();

        let legacy_index = to_string(&sample_entry("MyCrate", "1.0.0", "abc")).unwrap();
        std::fs::create_dir_all(root.join("My/Cr")).unwrap();
        std::fs::write(root.join("My/Cr/MyCrate"), &legacy_index).unwrap();
        registry
            .index
            .add_and_commit(vec!["My/Cr/MyCrate"], "legacy")
            .await
            .unwrap();
        std::fs::create_dir_all(registry.crates.join("My/Cr")).unwrap();
        std::fs::write(registry.crates.join("My/Cr/MyCrate-1.0.0.crate"), b"one").unwrap();
        // Interrupted after the first step of renaming `My` to `my`, in
        // the index and in the crates folder.
        let tmp_dir = format!("{CASE_RENAME_PREFIX}my");
        std::fs::rename(root.join("My"), root.join(&tmp_dir)).unwrap();
        std::fs::rename(registry.crates.join("My"), registry.crates.join(&tmp_dir)).unwrap();

        migrate_legacy_paths(&registry.index, &registry.crates)
            .await
            .unwrap();

        assert_eq!(
            read_to_string(root.join("my/cr/mycrate")).unwrap(),
            legacy_index
        );
        assert_eq!(committed_paths(&root), vec!["config.json", "my/cr/mycrate"]);
        assert!(!Registry::files_in(&root).contains(&tmp_dir));
        assert_eq!(
            std::fs::read(registry.crate_file("MyCrate", "1.0.0")).unwrap(),
            b"one"
        );
        assert!(!Registry::files_in(&registry.crates).contains(&tmp_dir));
    }

    /// Pre-#48 case collision: `MyCrate` (legacy path) and `mycrate`
    /// (lowercase path) both exist with disjoint versions. The migration
    /// must leave `MyCrate` entirely alone; in particular, its `.crate`
    /// files must not be moved into `mycrate`'s namespace, where they
    /// would be served as (and overwritten by publishes of) `mycrate`.
    #[tokio::test]
    async fn legacy_case_collision_is_not_migrated() {
        let registry = Registry::new().await;
        let root = registry.index.root().to_path_buf();

        registry
            .publish("mycrate", "1.0.0", b"lower")
            .await
            .unwrap();
        let lower_index = read_to_string(root.join("my/cr/mycrate")).unwrap();

        let legacy_index = to_string(&sample_entry("MyCrate", "9.9.9", "abc")).unwrap();
        std::fs::create_dir_all(root.join("My/Cr")).unwrap();
        std::fs::write(root.join("My/Cr/MyCrate"), &legacy_index).unwrap();
        registry
            .index
            .add_and_commit(vec!["My/Cr/MyCrate"], "legacy")
            .await
            .unwrap();
        let legacy_blob = registry.crates.join("My/Cr/MyCrate-9.9.9.crate");
        std::fs::create_dir_all(legacy_blob.parent().unwrap()).unwrap();
        std::fs::write(&legacy_blob, b"ONLY-COPY").unwrap();

        let head = registry.head();
        migrate_legacy_paths(&registry.index, &registry.crates)
            .await
            .unwrap();

        // Nothing was moved, overwritten, or committed.
        assert_eq!(registry.head(), head);
        assert_eq!(
            read_to_string(root.join("My/Cr/MyCrate")).unwrap(),
            legacy_index
        );
        assert_eq!(
            read_to_string(root.join("my/cr/mycrate")).unwrap(),
            lower_index
        );
        assert_eq!(std::fs::read(&legacy_blob).unwrap(), b"ONLY-COPY");
        assert!(!registry.crate_file("mycrate", "9.9.9").exists());
        assert_eq!(
            std::fs::read(registry.crate_file("mycrate", "1.0.0")).unwrap(),
            crate_tarball("mycrate", "1.0.0", b"lower")
        );

        // A later publish of `mycrate` at the legacy-only version must
        // not clobber `MyCrate`'s blob.
        registry.publish("mycrate", "9.9.9", b"new").await.unwrap();
        assert_eq!(std::fs::read(&legacy_blob).unwrap(), b"ONLY-COPY");
        assert_eq!(
            std::fs::read(registry.crate_file("mycrate", "9.9.9")).unwrap(),
            crate_tarball("mycrate", "9.9.9", b"new")
        );
        assert_eq!(
            read_to_string(root.join("My/Cr/MyCrate")).unwrap(),
            legacy_index
        );
    }

    /// The interrupted-migration recovery must not commit the deletion of
    /// a legacy index file whose lowercase counterpart is a *different*
    /// crate (pre-#48 case collision) as a completed move.
    #[tokio::test]
    async fn deleted_legacy_file_next_to_collided_crate_is_not_committed() {
        let registry = Registry::new().await;
        let root = registry.index.root().to_path_buf();

        registry
            .publish("mycrate", "1.0.0", b"lower")
            .await
            .unwrap();
        let legacy_index = to_string(&sample_entry("MyCrate", "9.9.9", "abc")).unwrap();
        std::fs::create_dir_all(root.join("My/Cr")).unwrap();
        std::fs::write(root.join("My/Cr/MyCrate"), &legacy_index).unwrap();
        registry
            .index
            .add_and_commit(vec!["My/Cr/MyCrate"], "legacy")
            .await
            .unwrap();
        std::fs::remove_file(root.join("My/Cr/MyCrate")).unwrap();

        let head = registry.head();
        migrate_legacy_paths(&registry.index, &registry.crates)
            .await
            .unwrap();

        assert_eq!(registry.head(), head);
        assert_eq!(
            registry.committed(Path::new("My/Cr/MyCrate")),
            Some(legacy_index)
        );
    }

    /// Lay out `MyCrate` the way pre-#48 versions did (index file and one
    /// `.crate` file under mixed-case paths) and commit the index file.
    async fn add_legacy_crate(registry: &Registry) {
        let root = registry.index.root();
        std::fs::create_dir_all(root.join("My/Cr")).unwrap();
        std::fs::write(
            root.join("My/Cr/MyCrate"),
            to_string(&sample_entry("MyCrate", "1.0.0", "abc")).unwrap(),
        )
        .unwrap();
        registry
            .index
            .add_and_commit(vec!["My/Cr/MyCrate"], "legacy")
            .await
            .unwrap();
        std::fs::create_dir_all(registry.crates.join("My/Cr")).unwrap();
        std::fs::write(registry.crates.join("My/Cr/MyCrate-1.0.0.crate"), b"one").unwrap();
    }

    fn migration_marker(registry: &Registry) -> PathBuf {
        registry.index.root().join(".git").join(MIGRATION_MARKER)
    }

    /// Run the full migration scan on a registry with `count` crates in
    /// one prefix directory (`co/mp`, as with company-prefixed names) and
    /// one legacy crate, so the scan is not skipped. Returns the report.
    async fn scan_with_crates_in_one_prefix(count: usize) -> MigrationReport {
        let registry = Registry::new().await;
        let root = registry.index.root().to_path_buf();
        std::fs::create_dir_all(root.join("co/mp")).unwrap();
        let mut paths = Vec::with_capacity(count);
        for i in 0..count {
            let name = format!("company-{i:05}");
            std::fs::write(
                root.join("co/mp").join(&name),
                to_string(&sample_entry(&name, "1.0.0", "abc")).unwrap(),
            )
            .unwrap();
            paths.push(format!("co/mp/{name}"));
        }
        registry.index.add_and_commit(paths, "many").await.unwrap();
        add_legacy_crate(&registry).await;

        let report = migrate_legacy_paths_report(&registry.index, &registry.crates)
            .await
            .unwrap();
        assert!(report.scanned);
        assert!(root.join("my/cr/mycrate").is_file());
        assert!(registry.crate_file("MyCrate", "1.0.0").is_file());
        assert_eq!(committed_paths(&root).len(), count + 2);
        report
    }

    /// The startup scan must take linear time even with thousands of
    /// crates in one prefix directory: every directory is listed once,
    /// not once per committed path (issue #75). Checked by counting
    /// directory reads, which must not grow with the number of crates;
    /// the time limit is only a generous backstop.
    #[tokio::test]
    async fn migration_scan_is_linear_in_one_prefix_dir() {
        let small = scan_with_crates_in_one_prefix(10).await;
        let started = std::time::Instant::now();
        let large = scan_with_crates_in_one_prefix(5000).await;
        let elapsed = started.elapsed();
        assert_eq!(
            small.dir_reads, large.dir_reads,
            "directory reads grow with the number of crates in one directory"
        );
        assert!(large.dir_reads <= 16, "{} directory reads", large.dir_reads);
        assert!(
            elapsed < std::time::Duration::from_secs(300),
            "migration took {elapsed:?}"
        );
    }

    /// Once a migration completed, its marker skips the scan on later
    /// starts, even if mixed-case paths show up again. Without the
    /// marker, a registry with nothing to migrate is not scanned either.
    #[tokio::test]
    async fn migration_marker_skips_the_scan() {
        let registry = Registry::new().await;
        let root = registry.index.root().to_path_buf();
        registry.publish("plain", "1.0.0", b"p").await.unwrap();
        let marker = migration_marker(&registry);

        // Nothing to migrate: no scan, but no marker either, as files may
        // only be missing temporarily.
        let report = migrate_legacy_paths_report(&registry.index, &registry.crates)
            .await
            .unwrap();
        assert!(!report.scanned);
        assert!(!marker.exists());

        // A completed migration writes the marker.
        add_legacy_crate(&registry).await;
        let report = migrate_legacy_paths_report(&registry.index, &registry.crates)
            .await
            .unwrap();
        assert!(report.scanned);
        assert!(marker.is_file());
        std::fs::remove_file(root.join("my/cr/mycrate")).unwrap();
        std::fs::remove_file(registry.crate_file("MyCrate", "1.0.0")).unwrap();
        registry
            .index
            .commit_changes(
                std::iter::empty::<PathBuf>(),
                vec!["my/cr/mycrate"],
                "remove",
            )
            .await
            .unwrap();

        // With the marker, legacy paths are not even looked for.
        add_legacy_crate(&registry).await;
        let head = registry.head();
        let report = migrate_legacy_paths_report(&registry.index, &registry.crates)
            .await
            .unwrap();
        assert!(!report.scanned);
        assert_eq!(registry.head(), head);
        assert!(root.join("My/Cr/MyCrate").is_file());

        // Without it, they are migrated, and the marker is written again.
        std::fs::remove_file(&marker).unwrap();
        let report = migrate_legacy_paths_report(&registry.index, &registry.crates)
            .await
            .unwrap();
        assert!(report.scanned);
        assert!(root.join("my/cr/mycrate").is_file());
        assert!(registry.crate_file("MyCrate", "1.0.0").is_file());
        assert!(marker.is_file());

        // A marker for another crates folder does not count.
        std::fs::write(
            &marker,
            "legacy path migration v1 complete\ncrates folder: /x\n",
        )
        .unwrap();
        add_legacy_crate(&registry).await;
        let report = migrate_legacy_paths_report(&registry.index, &registry.crates)
            .await
            .unwrap();
        assert!(report.scanned);
    }

    /// A failed migration writes no marker, so the next start scans again
    /// and finishes the job.
    #[tokio::test]
    async fn failed_migration_scans_again() {
        let registry = Registry::new().await;
        add_legacy_crate(&registry).await;
        let marker = migration_marker(&registry);
        // A file where the lowercase crate directory must go makes moving
        // the `.crate` file fail (after the index file was moved).
        std::fs::write(registry.crates.join("my"), b"in the way").unwrap();

        assert!(migrate_legacy_paths(&registry.index, &registry.crates)
            .await
            .is_err());
        assert!(!marker.exists());
        assert!(registry.crates.join("My/Cr/MyCrate-1.0.0.crate").is_file());

        std::fs::remove_file(registry.crates.join("my")).unwrap();
        let report = migrate_legacy_paths_report(&registry.index, &registry.crates)
            .await
            .unwrap();
        assert!(report.scanned);
        assert_eq!(
            std::fs::read(registry.crate_file("MyCrate", "1.0.0")).unwrap(),
            b"one"
        );
        assert!(marker.is_file());
    }

    /// A run that had to leave a case collision for manual resolution is
    /// not complete: no marker, so the crate is migrated once resolved.
    #[tokio::test]
    async fn unresolved_case_collision_writes_no_marker() {
        let registry = Registry::new().await;
        registry
            .publish("mycrate", "1.0.0", b"lower")
            .await
            .unwrap();
        add_legacy_crate(&registry).await;

        migrate_legacy_paths(&registry.index, &registry.crates)
            .await
            .unwrap();
        assert!(!migration_marker(&registry).exists());
        assert!(registry.index.root().join("My/Cr/MyCrate").is_file());
    }

    /// `.crate` files reached through a symlinked directory are migrated
    /// by the scan, so the fast path must not skip it (issue #75 review).
    #[cfg(unix)]
    #[tokio::test]
    async fn crate_files_behind_symlinks_are_still_migrated() {
        let registry = Registry::new().await;
        let root = registry.index.root().to_path_buf();
        // Index file already at its lowercase path (as after a run whose
        // crate file move failed); its `.crate` file is not.
        std::fs::create_dir_all(root.join("my/cr")).unwrap();
        std::fs::write(
            root.join("my/cr/mycrate"),
            to_string(&sample_entry("mycrAte", "1.0.0", "abc")).unwrap(),
        )
        .unwrap();
        registry
            .index
            .add_and_commit(vec!["my/cr/mycrate"], "lowercase")
            .await
            .unwrap();
        let real = registry.crates.with_file_name("crates-real");
        std::fs::create_dir_all(real.join("cr")).unwrap();
        std::fs::write(real.join("cr/mycrAte-1.0.0.crate"), b"one").unwrap();
        std::fs::create_dir_all(&registry.crates).unwrap();
        std::os::unix::fs::symlink(&real, registry.crates.join("my")).unwrap();

        let report = migrate_legacy_paths_report(&registry.index, &registry.crates)
            .await
            .unwrap();
        assert!(report.scanned);
        assert_eq!(
            std::fs::read(registry.crate_file("mycrAte", "1.0.0")).unwrap(),
            b"one"
        );
    }

    /// On a case-insensitive file system, committed dot files whose
    /// spelling on disk changed are moved in git by the scan, so the fast
    /// path must not skip it (issue #75 review).
    #[tokio::test]
    async fn respelled_dot_file_is_still_moved_in_git() {
        let Some(root) = case_insensitive_tempdir() else {
            return;
        };
        let registry = Registry::new_with_root(root).await;
        let root = registry.index.root().to_path_buf();
        std::fs::write(root.join(".gitignore"), "x\n").unwrap();
        registry
            .index
            .add_and_commit(vec![".gitignore"], "dot file")
            .await
            .unwrap();
        rename_case(&root, Path::new(".GitIgnore")).unwrap();

        let report = migrate_legacy_paths_report(&registry.index, &registry.crates)
            .await
            .unwrap();
        assert!(report.scanned);
        assert_eq!(committed_paths(&root), vec![".GitIgnore", "config.json"]);
    }

    /// Files in the index that are not index files (e.g. `LICENSE`) are
    /// never migrated, so they must not keep the marker from being
    /// written (issue #75 review).
    #[tokio::test]
    async fn unparsable_files_do_not_block_the_marker() {
        let registry = Registry::new().await;
        let root = registry.index.root().to_path_buf();
        std::fs::write(root.join("LICENSE"), "MIT\n").unwrap();
        registry
            .index
            .add_and_commit(vec!["LICENSE"], "license")
            .await
            .unwrap();
        let head = registry.head();

        let report = migrate_legacy_paths_report(&registry.index, &registry.crates)
            .await
            .unwrap();
        assert!(report.scanned);
        assert_eq!(registry.head(), head);
        assert!(migration_marker(&registry).is_file());
        let report = migrate_legacy_paths_report(&registry.index, &registry.crates)
            .await
            .unwrap();
        assert!(!report.scanned);
    }

    /// Run the migration while something is wrong, which must not write the
    /// marker, then `repair` it and check that the next run migrates
    /// `MyCrate` completely and only then writes the marker.
    async fn assert_migrated_after_repair(registry: &Registry, repair: impl FnOnce()) {
        let marker = migration_marker(registry);
        migrate_legacy_paths(&registry.index, &registry.crates)
            .await
            .unwrap();
        assert!(!marker.exists(), "marker written by an incomplete run");

        repair();
        let report = migrate_legacy_paths_report(&registry.index, &registry.crates)
            .await
            .unwrap();
        assert!(report.scanned);
        assert_eq!(
            std::fs::read(registry.crate_file("MyCrate", "1.0.0")).unwrap(),
            b"one"
        );
        assert_eq!(
            committed_paths(registry.index.root()),
            vec!["config.json", "my/cr/mycrate"]
        );
        // The migrated version is still immutable.
        assert!(registry
            .publish("MyCrate", "1.0.0", b"different")
            .await
            .is_err());
        assert!(marker.is_file());
    }

    /// Legacy index files that are truncated, emptied, not UTF-8 or missing
    /// are migrated once they are repaired (issue #75 review).
    #[tokio::test]
    async fn broken_index_file_is_migrated_once_repaired() {
        for broken in [
            Some(&b"{\"name\":\"MyCr"[..]),
            Some(b""),
            Some(b"\xff"),
            None,
        ] {
            let registry = Registry::new().await;
            add_legacy_crate(&registry).await;
            let dir = registry.index.root().join("My/Cr");
            let file = dir.join("MyCrate");
            let contents = std::fs::read(&file).unwrap();
            match broken {
                Some(broken) => std::fs::write(&file, broken).unwrap(),
                None => std::fs::remove_file(&file).unwrap(),
            }
            assert_migrated_after_repair(&registry, || std::fs::write(&file, contents).unwrap())
                .await;
        }
    }

    /// The same for an index file already at its lowercase path whose
    /// `.crate` file is not (issue #75 review).
    #[tokio::test]
    async fn broken_lowercase_index_file_is_migrated_once_repaired() {
        let registry = Registry::new().await;
        add_legacy_crate(&registry).await;
        let root = registry.index.root().to_path_buf();
        let file = root.join("my/cr/mycrate");
        let contents = std::fs::read(root.join("My/Cr/MyCrate")).unwrap();
        move_file(&root.join("My/Cr/MyCrate"), &file, &root).unwrap();
        registry
            .index
            .commit_changes(vec!["my/cr/mycrate"], vec!["My/Cr/MyCrate"], "lowercase")
            .await
            .unwrap();
        std::fs::write(&file, "{").unwrap();
        assert_migrated_after_repair(&registry, || std::fs::write(&file, contents).unwrap()).await;
    }

    /// Set the mode of `path`. Returns whether it is enforced (it is not
    /// for root, as in some CI containers).
    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32, probe: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        File::open(probe).is_err()
    }

    /// A legacy index file that cannot be read is migrated once it can be,
    /// even from a path where no index file belongs: without its contents,
    /// it cannot be ruled out (issue #75 review).
    #[cfg(unix)]
    #[tokio::test]
    async fn unreadable_index_file_is_migrated_once_readable() {
        for misplaced in [false, true] {
            let registry = Registry::new().await;
            add_legacy_crate(&registry).await;
            let root = registry.index.root();
            let mut file = root.join("My/Cr/MyCrate");
            if misplaced {
                let moved = root.join("MyCrate");
                move_file(&file, &moved, root).unwrap();
                registry
                    .index
                    .commit_changes(vec!["MyCrate"], vec!["My/Cr/MyCrate"], "misplaced")
                    .await
                    .unwrap();
                file = moved;
            }
            if !set_mode(&file, 0o000, &file) {
                return;
            }
            assert_migrated_after_repair(&registry, || {
                set_mode(&file, 0o644, &file);
            })
            .await;
        }
    }

    /// `.crate` files in a directory that cannot be searched are migrated
    /// once it can be (issue #75 review).
    #[cfg(unix)]
    #[tokio::test]
    async fn unsearchable_crate_dir_is_migrated_once_searchable() {
        let registry = Registry::new().await;
        add_legacy_crate(&registry).await;
        let dir = registry.crates.join("My/Cr");
        let file = dir.join("MyCrate-1.0.0.crate");
        if !set_mode(&dir, 0o600, &file) {
            set_mode(&dir, 0o755, &file);
            return;
        }
        assert_migrated_after_repair(&registry, || {
            set_mode(&dir, 0o755, &file);
        })
        .await;
    }

    /// `.crate` files are migrated even if the crates folder was missing
    /// or empty (e.g. not mounted) on an earlier start, whether that start
    /// ran the scan or found nothing to migrate (issue #75 review).
    #[tokio::test]
    async fn crates_folder_missing_once_is_migrated_later() {
        for (empty_dir, scan) in [(false, true), (true, true), (false, false), (true, false)] {
            let registry = Registry::new().await;
            add_legacy_crate(&registry).await;
            let root = registry.index.root().to_path_buf();
            if !scan {
                // Index already lowercase: nothing to migrate in sight.
                move_file(
                    &root.join("My/Cr/MyCrate"),
                    &root.join("my/cr/mycrate"),
                    &root,
                )
                .unwrap();
                registry
                    .index
                    .commit_changes(vec!["my/cr/mycrate"], vec!["My/Cr/MyCrate"], "lowercase")
                    .await
                    .unwrap();
            }
            let away = registry.crates.with_file_name("away");
            std::fs::rename(&registry.crates, &away).unwrap();
            if empty_dir {
                std::fs::create_dir(&registry.crates).unwrap();
            }
            assert_migrated_after_repair(&registry, || {
                if empty_dir {
                    std::fs::remove_dir(&registry.crates).unwrap();
                }
                std::fs::rename(&away, &registry.crates).unwrap();
            })
            .await;
        }
    }

    // Regression tests for issue #65: the uploaded `.crate` must be a
    // valid gzip'd tar containing `<name>-<vers>/Cargo.toml` matching the
    // publish metadata, or the publish is rejected without writing
    // anything.

    /// Publish `data` as the crate file of `name`@`vers` (with otherwise
    /// default metadata), expect it to be rejected, and check that
    /// nothing was written to the index or the crates folder. Returns
    /// the full error chain.
    async fn assert_publish_rejected(name: &str, vers: &str, data: &[u8]) -> String {
        let registry = Registry::new().await;
        let head_before = registry.head();
        let body = raw_publish_body(&test_support::metadata(name, vers), data);
        let err = publish_crate(body, registry.index.clone(), &registry.crates)
            .await
            .unwrap_err();
        let chain = format!("{:#}", err);
        assert!(chain.starts_with("invalid crate file: "), "{}", chain);

        assert_eq!(registry.head(), head_before);
        assert!(!registry.index_file(name).exists());
        assert!(
            !registry.crates.exists() || Registry::files_in(&registry.crates).is_empty(),
            "crates folder must stay empty"
        );
        assert_eq!(
            Registry::files_in(registry.index.root()),
            vec![".git".to_string(), "config.json".to_string()]
        );
        chain
    }

    #[tokio::test]
    async fn valid_crate_is_accepted() {
        let registry = Registry::new().await;
        registry
            .publish("good", "1.2.3-beta.1+b5", b"ok")
            .await
            .unwrap();
        assert_eq!(
            registry.versions("good"),
            vec!["1.2.3-beta.1+b5".to_string()]
        );
        let stored = std::fs::read(registry.crate_file("good", "1.2.3-beta.1+b5")).unwrap();
        assert_eq!(stored, crate_tarball("good", "1.2.3-beta.1+b5", b"ok"));
        let entries = read_entries(&registry.index_file("good")).unwrap();
        assert_eq!(
            entries.iter().next().unwrap().cksum,
            format!("{:x}", Sha256::digest(stored.as_slice()))
        );
    }

    #[tokio::test]
    async fn non_gzip_crate_is_rejected() {
        let chain = assert_publish_rejected("corrupt", "1.0.0", b"this is not a crate").await;
        assert!(
            chain.contains("not a valid gzip-compressed tar archive"),
            "{}",
            chain
        );
        // An empty crate file, too.
        assert_publish_rejected("corrupt", "1.0.0", b"").await;
    }

    #[tokio::test]
    async fn gzip_of_non_tar_is_rejected() {
        use std::io::Write as _;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&[0xab; 4096]).unwrap();
        let chain = assert_publish_rejected("notar", "1.0.0", &gz.finish().unwrap()).await;
        assert!(
            chain.contains("not a valid gzip-compressed tar archive"),
            "{}",
            chain
        );
    }

    #[tokio::test]
    async fn truncated_or_bit_flipped_crate_is_rejected() {
        let good = crate_tarball("trunc", "1.0.0", &[b'x'; 10_000]);
        let chain = assert_publish_rejected("trunc", "1.0.0", &good[..good.len() / 2]).await;
        assert!(
            chain.contains("not a valid gzip-compressed tar archive"),
            "{}",
            chain
        );

        // Corrupt the gzip trailer's CRC32: the data inflates fine, but
        // the checksum must still be verified.
        let mut bad_crc = good.clone();
        let n = bad_crc.len();
        bad_crc[n - 8] ^= 0xff;
        assert_publish_rejected("trunc", "1.0.0", &bad_crc).await;
    }

    #[tokio::test]
    async fn crate_without_manifest_is_rejected() {
        let data = test_support::tarball(&[("nomani-1.0.0/src/lib.rs".to_string(), b"")]);
        let chain = assert_publish_rejected("nomani", "1.0.0", &data).await;
        assert!(
            chain.contains("does not contain `nomani-1.0.0/Cargo.toml`"),
            "{}",
            chain
        );

        // A manifest in the wrong directory doesn't count either (and
        // the entry outside the expected prefix is rejected).
        let data = crate_tarball("other", "1.0.0", b"");
        let chain = assert_publish_rejected("nomani", "1.0.0", &data).await;
        assert!(chain.contains("is not below `nomani-1.0.0/`"), "{}", chain);
    }

    #[tokio::test]
    async fn crate_entries_outside_prefix_are_rejected() {
        let manifest = b"[package]\nname = \"esc\"\nversion = \"1.0.0\"\n";
        for path in [
            "esc-1.0.0-evil/x",
            "README.md",
            "esc-1.0.0/../x",
            "/esc-1.0.0/x",
        ] {
            let data = custom_tarball(&[
                (
                    "esc-1.0.0/Cargo.toml",
                    tar::EntryType::Regular,
                    manifest.as_ref(),
                    manifest.len() as u64,
                ),
                (path, tar::EntryType::Regular, b"x", 1),
            ]);
            let chain = assert_publish_rejected("esc", "1.0.0", &data).await;
            assert!(chain.contains("is not below `esc-1.0.0/`"), "{}", chain);
        }
    }

    /// Like `test_support::tarball`, but with full control over the
    /// entries' headers: `(path, entry type, contents, logical size)`.
    /// Paths are written into the header verbatim (allowing `..`).
    fn custom_tarball(entries: &[(&str, tar::EntryType, &[u8], u64)]) -> Vec<u8> {
        use std::io::Write as _;
        let mut builder = tar::Builder::new(Vec::new());
        for (path, entry_type, contents, size) in entries {
            let mut header = tar::Header::new_gnu();
            header.as_gnu_mut().unwrap().name[..path.len()].copy_from_slice(path.as_bytes());
            header.set_size(*size);
            header.set_mode(0o644);
            header.set_entry_type(*entry_type);
            header.set_cksum();
            builder.append(&header, *contents).unwrap();
        }
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&builder.into_inner().unwrap()).unwrap();
        gz.finish().unwrap()
    }

    const SHADOW_MANIFEST: &[u8] = b"[package]\nname = \"shadow\"\nversion = \"1.0.0\"\n";

    #[tokio::test]
    async fn non_regular_entries_are_rejected() {
        use tar::EntryType;
        let manifest = (
            "shadow-1.0.0/Cargo.toml",
            EntryType::Regular,
            SHADOW_MANIFEST,
            SHADOW_MANIFEST.len() as u64,
        );
        for entry_type in [
            EntryType::Symlink,
            EntryType::Link,
            EntryType::Continuous,
            EntryType::Fifo,
            EntryType::Char,
            EntryType::Block,
            EntryType::new(b'Z'),
        ] {
            // Both as an extra file and as a second `Cargo.toml` that
            // cargo would extract over the validated one.
            for path in ["shadow-1.0.0/src/lib.rs", "shadow-1.0.0/Cargo.toml"] {
                let data = custom_tarball(&[manifest, (path, entry_type, b"", 0)]);
                let chain = assert_publish_rejected("shadow", "1.0.0", &data).await;
                assert!(
                    chain.contains("is not a regular file"),
                    "{:?} {}: {}",
                    entry_type,
                    path,
                    chain
                );
            }
        }
    }

    #[test]
    fn sparse_entry_cannot_bypass_size_limit() {
        // A GNU sparse entry whose single data block sits at a 4 GiB
        // offset: `tar` would synthesize the hole's zeros itself, without
        // them ever passing through the decompressor.
        let mut header = tar::Header::new_gnu();
        header.set_path("shadow-1.0.0/src/lib.rs").unwrap();
        header.set_entry_type(tar::EntryType::GNUSparse);
        header.set_mode(0o644);
        header.set_size(512);
        {
            let gnu = header.as_gnu_mut().unwrap();
            let offset = 1u64 << 32;
            gnu.sparse[0].offset = format!("{:011o}\0", offset).as_bytes().try_into().unwrap();
            gnu.sparse[0].numbytes = *b"00000001000\0";
            gnu.realsize = format!("{:011o}\0", offset + 512)
                .as_bytes()
                .try_into()
                .unwrap();
        }
        header.set_cksum();
        let mut builder = tar::Builder::new(Vec::new());
        let mut manifest_header = tar::Header::new_gnu();
        manifest_header.set_size(SHADOW_MANIFEST.len() as u64);
        manifest_header.set_mode(0o644);
        builder
            .append_data(
                &mut manifest_header,
                "shadow-1.0.0/Cargo.toml",
                SHADOW_MANIFEST,
            )
            .unwrap();
        builder.append(&header, &[0u8; 512][..]).unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut gz, &builder.into_inner().unwrap()).unwrap();
        let data = gz.finish().unwrap();

        let err = validate_crate_tarball(&data, "shadow", "1.0.0").unwrap_err();
        assert!(
            format!("{:#}", err).contains("not a regular file"),
            "{:#}",
            err
        );
    }

    #[test]
    fn declared_sizes_count_against_the_limit() {
        // Regular entries' declared sizes are checked before reading.
        let data = custom_tarball(&[
            ("lim-1.0.0/Cargo.toml", tar::EntryType::Regular, b"", 0),
            ("lim-1.0.0/a", tar::EntryType::Regular, &[0u8; 600], 600),
            ("lim-1.0.0/b", tar::EntryType::Regular, &[0u8; 600], 600),
        ]);
        let err = validate_crate_tarball_with_limit(&data, "lim", "1.0.0", 1000).unwrap_err();
        assert!(
            format!("{:#}", err).contains("exceeds the maximum unpacked size"),
            "{:#}",
            err
        );
    }

    #[tokio::test]
    async fn duplicate_or_case_conflicting_manifest_is_rejected() {
        let other = b"[package]\nname = \"other\"\nversion = \"9.9.9\"\n";
        let data = test_support::tarball(&[
            ("shadow-1.0.0/Cargo.toml".to_string(), SHADOW_MANIFEST),
            ("shadow-1.0.0/Cargo.toml".to_string(), other),
        ]);
        let chain = assert_publish_rejected("shadow", "1.0.0", &data).await;
        assert!(chain.contains("more than once"), "{}", chain);

        let data = test_support::tarball(&[
            ("shadow-1.0.0/Cargo.toml".to_string(), SHADOW_MANIFEST),
            ("shadow-1.0.0/cargo.TOML".to_string(), other),
        ]);
        let chain = assert_publish_rejected("shadow", "1.0.0", &data).await;
        assert!(
            chain.contains("conflicts with `shadow-1.0.0/Cargo.toml`"),
            "{}",
            chain
        );
    }

    #[tokio::test]
    async fn trailing_data_after_gzip_stream_is_rejected() {
        let mut data = crate_tarball("trail", "1.0.0", b"x");
        data.extend_from_slice(b"junk");
        let chain = assert_publish_rejected("trail", "1.0.0", &data).await;
        assert!(chain.contains("trailing data"), "{}", chain);
    }

    #[test]
    fn directory_entries_are_accepted() {
        let data = custom_tarball(&[
            ("dirs-1.0.0/", tar::EntryType::Directory, b"", 0),
            (
                "dirs-1.0.0/Cargo.toml",
                tar::EntryType::Regular,
                b"[package]\nname = \"dirs\"\nversion = \"1.0.0\"\n",
                42,
            ),
        ]);
        validate_crate_tarball(&data, "dirs", "1.0.0").unwrap();
    }

    #[tokio::test]
    async fn crate_with_mismatched_name_is_rejected() {
        // The tarball's directory matches, but the manifest names a
        // different package.
        let manifest = b"[package]\nname = \"evil\"\nversion = \"1.0.0\"\n";
        let data = test_support::tarball(&[("victim-1.0.0/Cargo.toml".to_string(), manifest)]);
        let chain = assert_publish_rejected("victim", "1.0.0", &data).await;
        assert!(
            chain.contains("crate name in `victim-1.0.0/Cargo.toml` (`evil`) does not match the published name `victim`"),
            "{}",
            chain
        );

        // Names are compared exactly (cargo does not normalize them).
        let data = crate_tarball("Victim", "1.0.0", b"");
        let chain = assert_publish_rejected("victim", "1.0.0", &data).await;
        assert!(chain.contains("is not below `victim-1.0.0/`"), "{}", chain);
        let manifest = b"[package]\nname = \"Victim\"\nversion = \"1.0.0\"\n";
        let data = test_support::tarball(&[("victim-1.0.0/Cargo.toml".to_string(), manifest)]);
        assert_publish_rejected("victim", "1.0.0", &data).await;
    }

    #[tokio::test]
    async fn crate_with_mismatched_version_is_rejected() {
        let manifest = b"[package]\nname = \"vm\"\nversion = \"2.0.0\"\n";
        let data = test_support::tarball(&[("vm-1.0.0/Cargo.toml".to_string(), manifest)]);
        let chain = assert_publish_rejected("vm", "1.0.0", &data).await;
        assert!(
            chain.contains("crate version in `vm-1.0.0/Cargo.toml` (`2.0.0`) does not match the published version `1.0.0`"),
            "{}",
            chain
        );

        // A missing version or package section, or an unparsable manifest.
        for manifest in [
            "[package]\nname = \"vm\"\n",
            "[dependencies]\n",
            "this is = not [toml",
        ] {
            let data =
                test_support::tarball(&[("vm-1.0.0/Cargo.toml".to_string(), manifest.as_bytes())]);
            assert_publish_rejected("vm", "1.0.0", &data).await;
        }
    }

    #[test]
    fn decompression_is_size_bounded() {
        // A highly compressible payload: ~4 MiB of zeros compresses to a
        // few KiB.
        let bomb = crate_tarball("bomb", "1.0.0", &vec![0u8; 4 * 1024 * 1024]);
        assert!(bomb.len() < 64 * 1024);
        let err =
            validate_crate_tarball_with_limit(&bomb, "bomb", "1.0.0", 1024 * 1024).unwrap_err();
        assert!(
            format!("{:#}", err).contains("exceeds the maximum unpacked size"),
            "{:#}",
            err
        );
        // Within the limit it's fine, and the default limit is applied by
        // `validate_crate_tarball`.
        validate_crate_tarball_with_limit(&bomb, "bomb", "1.0.0", 8 * 1024 * 1024).unwrap();
        validate_crate_tarball(&bomb, "bomb", "1.0.0").unwrap();
        assert_eq!(MAX_CRATE_UNPACKED_SIZE, 512 * 1024 * 1024);
    }

    #[tokio::test]
    async fn oversized_manifest_is_rejected() {
        let mut manifest = b"[package]\nname = \"big\"\nversion = \"1.0.0\"\n".to_vec();
        manifest.resize(MAX_CRATE_MANIFEST_SIZE as usize, b'\n');
        let data = test_support::tarball(&[("big-1.0.0/Cargo.toml".to_string(), &manifest)]);
        validate_crate_tarball(&data, "big", "1.0.0").unwrap();

        manifest.push(b'\n');
        let data = test_support::tarball(&[("big-1.0.0/Cargo.toml".to_string(), &manifest)]);
        let chain = assert_publish_rejected("big", "1.0.0", &data).await;
        assert!(
            chain.contains("is too large (524289 bytes, the limit is 524288)"),
            "{}",
            chain
        );
    }

    // Regression tests for issue #92: `tar` reads long names, long links
    // and local pax headers into memory, so their size must be bounded.

    const META_MANIFEST: &[u8] = b"[package]\nname = \"meta\"\nversion = \"1.0.0\"\n";

    /// A crate `meta`@`1.0.0` with an entry of type `metadata_type` holding
    /// `metadata` in front of its last file.
    fn tarball_with_metadata(metadata_type: tar::EntryType, metadata: &[u8]) -> Vec<u8> {
        custom_tarball(&[
            (
                "meta-1.0.0/Cargo.toml",
                tar::EntryType::Regular,
                META_MANIFEST,
                META_MANIFEST.len() as u64,
            ),
            ("metadata", metadata_type, metadata, metadata.len() as u64),
            ("meta-1.0.0/a", tar::EntryType::Regular, b"x", 1),
        ])
    }

    /// Metadata of (at least) `len` bytes that is valid for the given type.
    fn entry_metadata(metadata_type: tar::EntryType, len: usize) -> Vec<u8> {
        if metadata_type == tar::EntryType::XHeader {
            // "<record length> <key>=<value>\n"; pad the length to 10 digits.
            let value = "x".repeat(len);
            let record_len = 10 + " comment=".len() + value.len() + 1;
            format!("{:010} comment={}\n", record_len, value).into_bytes()
        } else {
            format!("meta-1.0.0/{}", "x".repeat(len)).into_bytes()
        }
    }

    #[tokio::test]
    async fn oversized_entry_metadata_is_rejected() {
        for metadata_type in [
            tar::EntryType::GNULongName,
            tar::EntryType::GNULongLink,
            tar::EntryType::XHeader,
        ] {
            let small = entry_metadata(metadata_type, 8 * 1024);
            let data = tarball_with_metadata(metadata_type, &small);
            validate_crate_tarball(&data, "meta", "1.0.0").unwrap();

            for len in [MAX_ENTRY_METADATA_SIZE as usize, 4 * 1024 * 1024] {
                let big = entry_metadata(metadata_type, len);
                let data = tarball_with_metadata(metadata_type, &big);
                let chain = assert_publish_rejected("meta", "1.0.0", &data).await;
                assert!(
                    chain.contains("of an entry exceeds 65536 bytes"),
                    "{:?}: {}",
                    metadata_type,
                    chain
                );
            }
        }
    }

    #[tokio::test]
    async fn crate_with_long_path_is_accepted() {
        let path = format!("meta-1.0.0/src/{}/{}.rs", "d".repeat(120), "f".repeat(120));
        let data = test_support::tarball(&[
            ("meta-1.0.0/Cargo.toml".to_string(), META_MANIFEST),
            (path, b"x"),
        ]);
        let registry = Registry::new().await;
        let body = raw_publish_body(&test_support::metadata("meta", "1.0.0"), &data);
        publish_crate(body, registry.index.clone(), &registry.crates)
            .await
            .unwrap();
        assert_eq!(registry.versions("meta"), vec!["1.0.0".to_string()]);
    }

    #[tokio::test]
    async fn crate_with_leading_pax_global_header_is_accepted() {
        // The second one is larger than the metadata limit, which does not
        // apply as global headers are not read into memory.
        for len in [40, 2 * MAX_ENTRY_METADATA_SIZE as usize] {
            let global = entry_metadata(tar::EntryType::XHeader, len);
            let data = custom_tarball(&[
                (
                    "pax_global_header",
                    tar::EntryType::XGlobalHeader,
                    &global,
                    global.len() as u64,
                ),
                (
                    "meta-1.0.0/Cargo.toml",
                    tar::EntryType::Regular,
                    META_MANIFEST,
                    META_MANIFEST.len() as u64,
                ),
            ]);
            let registry = Registry::new().await;
            let body = raw_publish_body(&test_support::metadata("meta", "1.0.0"), &data);
            publish_crate(body, registry.index.clone(), &registry.crates)
                .await
                .unwrap();
            assert_eq!(registry.versions("meta"), vec!["1.0.0".to_string()]);
        }
    }

    /// Publish `name`@`1.0.0` through `queue`.
    async fn publish_queued(registry: &Registry, queue: &PublishQueue, name: &str) -> Result<()> {
        super::publish_crate(
            publish_body(name, "1.0.0", b"x"),
            registry.index.clone(),
            &registry.crates,
            queue,
        )
        .await
    }

    /// Check that `result` is a [`Busy`] error and that nothing was written.
    fn assert_busy(registry: &Registry, head_before: git2::Oid, result: Result<()>) {
        let err = result.unwrap_err();
        assert!(err.downcast_ref::<Busy>().is_some(), "{:#}", err);
        assert_eq!(registry.head(), head_before);
        assert_eq!(
            Registry::files_in(registry.index.root()),
            vec![".git".to_string(), "config.json".to_string()]
        );
        assert!(!registry.crates.exists());
    }

    #[tokio::test]
    async fn concurrent_validations_are_bounded() {
        let registry = Registry::new().await;
        let queue = PublishQueue::default();
        let permits = queue
            .validations
            .acquire_many(MAX_CONCURRENT_VALIDATIONS as u32)
            .await
            .unwrap();
        let publish = publish_queued(&registry, &queue, "queued");
        tokio::pin!(publish);
        tokio::time::timeout(Duration::from_secs(1), &mut publish)
            .await
            .expect_err("publish must wait for a validation permit");
        assert!(!registry.index_file("queued").exists());

        drop(permits);
        publish.await.unwrap();
        assert_eq!(registry.versions("queued"), vec!["1.0.0".to_string()]);
    }

    // Regression tests for issue #120: the number of admitted publishes and
    // the time they wait must be bounded.

    #[tokio::test]
    async fn publish_beyond_the_queue_bound_is_refused() {
        let registry = Registry::new().await;
        let head = registry.head();
        let queue = PublishQueue::default();
        let permits = queue
            .validations
            .acquire_many(MAX_CONCURRENT_VALIDATIONS as u32)
            .await
            .unwrap();
        let names: Vec<_> = (0..MAX_PENDING_PUBLISHES)
            .map(|i| format!("queued{i}"))
            .collect();
        let mut waiting =
            futures::future::join_all(names.iter().map(|n| publish_queued(&registry, &queue, n)));
        // The first poll takes the slots; no validation can start.
        assert!(futures::poll!(&mut waiting).is_pending());

        assert_busy(
            &registry,
            head,
            publish_queued(&registry, &queue, "refused").await,
        );

        drop(permits);
        for result in waiting.await {
            result.unwrap();
        }
        // All slots are free again.
        assert_eq!(queue.slots.available_permits(), MAX_PENDING_PUBLISHES);
        publish_queued(&registry, &queue, "refused").await.unwrap();
    }

    #[tokio::test]
    async fn publish_waiting_too_long_is_refused() {
        let registry = Registry::new().await;
        let head = registry.head();
        let queue = PublishQueue {
            max_wait: Duration::from_millis(50),
            ..PublishQueue::default()
        };
        let _permits = queue
            .validations
            .acquire_many(MAX_CONCURRENT_VALIDATIONS as u32)
            .await
            .unwrap();
        assert_busy(
            &registry,
            head,
            publish_queued(&registry, &queue, "slow").await,
        );
        assert_eq!(queue.slots.available_permits(), MAX_PENDING_PUBLISHES);
    }

    /// A publish whose client disconnects (so its future is dropped) keeps
    /// its validation permit and its slot until the validation has ended.
    #[test]
    fn disconnected_publish_keeps_its_permits_until_validation_ends() {
        // The only blocking thread is kept busy, so the validation cannot
        // end before `unblock` is used.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let registry = Registry::new().await;
            let head = registry.head();
            let queue = PublishQueue::default();
            let (unblock, blocked) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || blocked.recv());

            {
                let publish = publish_queued(&registry, &queue, "gone");
                tokio::pin!(publish);
                assert!(futures::poll!(&mut publish).is_pending());
            }
            let free = || {
                (
                    queue.validations.available_permits(),
                    queue.slots.available_permits(),
                )
            };
            assert_eq!(
                free(),
                (MAX_CONCURRENT_VALIDATIONS - 1, MAX_PENDING_PUBLISHES - 1)
            );

            unblock.send(()).unwrap();
            blocker.await.unwrap().unwrap();
            tokio::time::timeout(Duration::from_secs(30), async {
                while free() != (MAX_CONCURRENT_VALIDATIONS, MAX_PENDING_PUBLISHES) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the permits must be released once the validation has ended");
            assert_eq!(registry.head(), head);
        });
    }

    #[test]
    fn legacy_project_section_is_accepted() {
        let manifest = b"[project]\nname = \"old\"\nversion = \"0.1.0\"\n";
        let data = test_support::tarball(&[("old-0.1.0/Cargo.toml".to_string(), manifest)]);
        validate_crate_tarball(&data, "old", "0.1.0").unwrap();
    }

    #[test]
    fn write_file_atomically_replaces_content() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("file");
        write_file_atomically(&path, b"first, longer content").unwrap();
        write_file_atomically(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        assert_eq!(Registry::files_in(dir.path()), vec!["file".to_string()]);
    }

    /// Atomically written files must get the usual permissions (like
    /// `File::create`), not `NamedTempFile`'s default 0600.
    #[cfg(unix)]
    #[test]
    fn write_file_atomically_uses_default_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempdir().unwrap();
        let reference = dir.path().join("reference");
        File::create(&reference).unwrap();
        let path = dir.path().join("file");
        write_file_atomically(&path, b"data").unwrap();

        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), mode(&reference));
    }
}
