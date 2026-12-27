//! Carrying crates, plus their index entries, in pack files (issue #63).
//!
//! `pack --crates-lockfile Cargo.lock` / `--crates name@version` downloads
//! the `.crate` files and index entries of the requested crates.io crates
//! and adds them to the pack under `crates-pack/`:
//!
//! ```text
//! crates-pack/index/<crate path>/<name>               index entries (JSON lines)
//! crates-pack/crates/<crate path>/<name>-<vers>.crate  the crates
//! ```
//!
//! `<crate path>` and the lowercased names are the same layout publish
//! uses for the registry's own `index/` and `crates/` folders (#48).
//!
//! `unpack` / `PUT /api/load-pack-file` verify every packed crate against
//! the `cksum` in its index entry (the pack is rejected as a whole if any
//! check fails), then merge the crates into the registry under the index
//! publish lock, the same way a publish does (#43): `.crate` files first,
//! index files atomically, then a git commit, with rollback on failure.
//! Versions that already exist with the same checksum are skipped; a
//! version that exists with a different checksum rejects the pack.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, ensure, Context, Result};
use futures::StreamExt;
use reqwest::header::{HeaderValue, USER_AGENT};
use reqwest::{Client, StatusCode};
use serde_json::{from_str, to_string};
use tempfile::TempDir;
use thiserror::Error;
use tracing::{info, warn};

use crate::cli::PackArgs;
use crate::download::download;
use crate::index::Entry;
use crate::pack::sha256_file;
use crate::publish::{
    crate_file_name, crate_path, find_conflicting_crate, index_file_name, is_valid_crate_name,
    is_valid_crate_version, normalized_crate_name, remove_empty_dirs, rollback_publish,
    write_file_atomically,
};

/// Top-level directory of a pack holding crates and their index entries.
pub(crate) const CRATES_PACK_DIR: &str = "crates-pack";

/// `Cargo.lock` `source` values that denote crates.io.
const CRATES_IO_SOURCES: &[&str] = &[
    "registry+https://github.com/rust-lang/crates.io-index",
    "sparse+https://index.crates.io/",
];

fn pack_index_dir() -> PathBuf {
    Path::new(CRATES_PACK_DIR).join("index")
}

fn pack_crates_dir() -> PathBuf {
    Path::new(CRATES_PACK_DIR).join("crates")
}

/// Whether `rel` (relative to the pack root) is part of the crates area.
pub(crate) fn is_crates_pack_path(rel: &Path) -> bool {
    rel.starts_with(CRATES_PACK_DIR)
}

/// Relative path of a crate's index file (`<crate path>/<lowercase name>`).
fn index_rel(name: &str) -> PathBuf {
    crate_path(name).join(index_file_name(name))
}

/// Relative path of a `.crate` file (`<crate path>/<name>-<vers>.crate`).
fn crate_rel(name: &str, vers: &str) -> PathBuf {
    crate_path(name).join(crate_file_name(name, vers))
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Bring an index entry into the shape publish writes (#51): features
/// using `dep:` / `?/` syntax live in `features2` with `v: 2`, plain ones
/// in `features`; an empty `rust_version` is dropped.
pub(crate) fn normalize_entry(mut entry: Entry) -> Entry {
    let mut all = std::mem::take(&mut entry.features);
    if let Some(features2) = entry.features2.take() {
        all.extend(features2);
    }
    let (features, features2) = Entry::split_features(all);
    entry.v = features2.as_ref().map(|_| Entry::FEATURES2_SCHEMA_VERSION);
    entry.features = features;
    entry.features2 = features2;
    entry.rust_version = entry
        .rust_version
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    entry
}

// ---------------------------------------------------------------------
// Pack side
// ---------------------------------------------------------------------

/// A crate version requested for packing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CrateRequest {
    pub name: String,
    pub vers: String,
    /// The checksum `Cargo.lock` recorded, if any; must match the index.
    pub checksum: Option<String>,
}

/// The crates.io crates of a `Cargo.lock`, and descriptions of the
/// packages that were skipped (path/workspace, git, other registries).
#[derive(Debug, Default)]
pub(crate) struct LockedCrates {
    pub crates: Vec<CrateRequest>,
    pub skipped: Vec<String>,
}

/// Parse a `Cargo.lock` (format v1 to v4).
pub(crate) fn parse_lockfile(contents: &str) -> Result<LockedCrates> {
    let lock: toml::Table = contents.parse().context("invalid Cargo.lock (not TOML)")?;
    // Lockfile v1 keeps checksums in `[metadata]` as
    // `"checksum <name> <version> (<source>)" = "<sha256>"`.
    let v1_checksums: HashMap<String, String> = lock
        .get("metadata")
        .and_then(|m| m.as_table())
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| Some((k.strip_prefix("checksum ")?.to_string(), v.as_str()?)))
                .map(|(k, v)| (k, v.to_string()))
                .collect()
        })
        .unwrap_or_default();

    let mut out = LockedCrates::default();
    let Some(packages) = lock.get("package") else {
        return Ok(out);
    };
    let packages = packages
        .as_array()
        .ok_or_else(|| anyhow!("invalid Cargo.lock: `package` is not an array"))?;
    for package in packages {
        let field = |key: &str| package.get(key).and_then(|v| v.as_str());
        let (Some(name), Some(vers)) = (field("name"), field("version")) else {
            bail!("invalid Cargo.lock: a [[package]] lacks `name` or `version`");
        };
        ensure!(
            is_valid_crate_name(name) && is_valid_crate_version(vers),
            "invalid Cargo.lock: invalid package name/version {name:?} {vers:?}"
        );
        match field("source") {
            None => out.skipped.push(format!(
                "{name} {vers} (path dependency or workspace member)"
            )),
            Some(source) if source.starts_with("git+") => {
                out.skipped.push(format!("{name} {vers} (git dependency)"))
            }
            Some(source) if CRATES_IO_SOURCES.contains(&source) => {
                let checksum = field("checksum")
                    .map(str::to_string)
                    .or_else(|| {
                        v1_checksums
                            .get(&format!("{name} {vers} ({source})"))
                            .cloned()
                    })
                    .map(|c| c.to_ascii_lowercase());
                if let Some(c) = &checksum {
                    ensure!(
                        is_sha256_hex(c),
                        "invalid Cargo.lock: malformed checksum for {name} {vers}"
                    );
                }
                out.crates.push(CrateRequest {
                    name: name.to_string(),
                    vers: vers.to_string(),
                    checksum,
                });
            }
            Some(source) => out.skipped.push(format!(
                "{name} {vers} (from {source}; only crates.io crates can be packed)"
            )),
        }
    }
    Ok(out)
}

/// Parse a `--crates` item: `name@version`.
pub(crate) fn parse_crate_spec(spec: &str) -> Result<CrateRequest> {
    let (name, vers) = spec
        .trim()
        .split_once('@')
        .ok_or_else(|| anyhow!("invalid crate {spec:?}: expected NAME@VERSION"))?;
    ensure!(
        is_valid_crate_name(name),
        "invalid crate name {name:?} in {spec:?}"
    );
    ensure!(
        is_valid_crate_version(vers),
        "invalid crate version {vers:?} in {spec:?}"
    );
    Ok(CrateRequest {
        name: name.to_string(),
        vers: vers.to_string(),
        checksum: None,
    })
}

/// Every crate requested via `--crates-lockfile` and `--crates`,
/// deduplicated. Conflicting lockfile checksums for one version are an
/// error.
pub(crate) fn requested_crates(args: &PackArgs) -> Result<Vec<CrateRequest>> {
    let mut all = Vec::new();
    for lockfile in &args.crates_lockfiles {
        let contents = fs::read_to_string(lockfile)
            .with_context(|| format!("failed to read {}", lockfile.display()))?;
        let locked = parse_lockfile(&contents)
            .with_context(|| format!("failed to parse {}", lockfile.display()))?;
        if !locked.skipped.is_empty() {
            warn!(
                "{}: skipping {} package(s) that are not crates.io crates: {}",
                lockfile.display(),
                locked.skipped.len(),
                locked.skipped.join(", ")
            );
        }
        all.extend(locked.crates);
    }
    for spec in &args.crates {
        all.push(parse_crate_spec(spec)?);
    }

    let mut by_key: BTreeMap<(String, String), CrateRequest> = BTreeMap::new();
    for request in all {
        let key = (request.name.to_ascii_lowercase(), request.vers.clone());
        match by_key.get_mut(&key) {
            None => {
                by_key.insert(key, request);
            }
            Some(existing) => match (&existing.checksum, &request.checksum) {
                (Some(a), Some(b)) if a != b => bail!(
                    "conflicting checksums for {} {} in the given lockfiles",
                    request.name,
                    request.vers
                ),
                (None, Some(_)) => existing.checksum = request.checksum,
                _ => {}
            },
        }
    }
    Ok(by_key.into_values().collect())
}

fn user_agent() -> HeaderValue {
    HeaderValue::from_str(&format!("Offline Mirror/{}", env!("CARGO_PKG_VERSION")))
        .expect("valid user agent")
}

/// Fetch a crate's index file from a sparse index, with retries. Returns
/// its raw JSON lines.
async fn fetch_index_file(
    client: &Client,
    index_url: &str,
    name: &str,
    retries: usize,
) -> Result<String> {
    let rel = index_rel(name)
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/");
    let url = format!("{}/{}", index_url.trim_end_matches('/'), rel);
    let mut last_err = None;
    for attempt in 0..=retries {
        if attempt > 0 {
            // Back off between attempts (0.5 s, 1 s, 2 s, ... capped at
            // 8 s) instead of hammering the index, e.g. when rate limited.
            let delay = 500u64 << (attempt - 1).min(4);
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }
        match client
            .get(&url)
            .header(USER_AGENT, user_agent())
            .send()
            .await
        {
            Ok(response) if response.status() == StatusCode::NOT_FOUND => {
                bail!("crate {name} not found in the index ({url})")
            }
            Ok(response) if response.status().is_success() => match response.text().await {
                Ok(text) => return Ok(text),
                Err(e) => last_err = Some(anyhow!(e)),
            },
            Ok(response) => last_err = Some(anyhow!("HTTP {} for {url}", response.status())),
            Err(e) => last_err = Some(anyhow!(e)),
        }
    }
    Err(last_err
        .unwrap_or_else(|| anyhow!("no attempt made"))
        .context(format!(
            "failed to fetch the index entry of {name} from {url}"
        )))
}

/// Find `vers` in a crate's index file (as served by a sparse index).
fn find_index_entry(contents: &str, request: &CrateRequest) -> Result<Entry> {
    for line in contents.lines().filter(|l| !l.trim().is_empty()) {
        // Look at the version first: lines for other versions may use
        // fields our `Entry` doesn't model and must not fail the pack.
        let value: serde_json::Value = match from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if value.get("vers").and_then(|v| v.as_str()) != Some(request.vers.as_str()) {
            continue;
        }
        let entry: Entry = serde_json::from_value(value).with_context(|| {
            format!("invalid index entry for {} {}", request.name, request.vers)
        })?;
        ensure!(
            entry.name.eq_ignore_ascii_case(&request.name) && is_valid_crate_name(&entry.name),
            "index entry for {} {} has unexpected name {:?}",
            request.name,
            request.vers,
            entry.name
        );
        let cksum = entry.cksum.to_ascii_lowercase();
        ensure!(
            is_sha256_hex(&cksum),
            "index entry for {} {} has a malformed checksum",
            request.name,
            request.vers
        );
        if let Some(locked) = &request.checksum {
            ensure!(
                *locked == cksum,
                "checksum of {} {} in Cargo.lock ({locked}) does not match the index ({cksum})",
                request.name,
                request.vers
            );
        }
        let mut entry = normalize_entry(entry);
        entry.cksum = cksum;
        return Ok(entry);
    }
    bail!(
        "version {} of crate {} not found in the index",
        request.vers,
        request.name
    )
}

/// Download every crate requested in `args` (and its index entry) into
/// `<pack_root>/crates-pack/`. Each `.crate` is verified against the
/// index `cksum` (retrying up to `--retries` times) before it is added.
/// Returns the number of crate versions packed.
pub(crate) async fn collect_crates(pack_root: &Path, args: &PackArgs) -> Result<usize> {
    let requests = requested_crates(args)?;
    if requests.is_empty() {
        return Ok(0);
    }
    info!("Packing {} crate version(s)", requests.len());
    let client = Client::new();

    // One index fetch per crate name.
    let mut by_name: BTreeMap<String, Vec<CrateRequest>> = BTreeMap::new();
    for request in requests {
        by_name
            .entry(request.name.to_ascii_lowercase())
            .or_default()
            .push(request);
    }
    let index_results: Vec<Result<Vec<Entry>>> = futures::stream::iter(by_name.into_values())
        .map(|requests| {
            let client = client.clone();
            async move {
                let contents =
                    fetch_index_file(&client, &args.crates_index, &requests[0].name, args.retries)
                        .await?;
                requests
                    .iter()
                    .map(|r| find_index_entry(&contents, r))
                    .collect()
            }
        })
        .buffer_unordered(args.threads.max(1))
        .collect()
        .await;
    let mut entries = Vec::new();
    let mut errors = Vec::new();
    for result in index_results {
        match result {
            Ok(found) => entries.extend(found),
            Err(e) => errors.push(format!("{e:#}")),
        }
    }
    if !errors.is_empty() {
        errors.sort();
        bail!(
            "failed to resolve {} crate(s): {}",
            errors.len(),
            errors.join("; ")
        );
    }

    // Download into a scratch directory: failed attempts leave
    // `.part` / `.badsha256` / `.notfound` files behind that must not end
    // up in the pack.
    let scratch = TempDir::new()?;
    let user_agent = user_agent();
    let download_results: Vec<Result<()>> = futures::stream::iter(entries.iter())
        .map(|entry| {
            let client = client.clone();
            let user_agent = user_agent.clone();
            let scratch = scratch.path().to_path_buf();
            async move {
                // Names and versions are validated to `[A-Za-z0-9_.+-]`;
                // only `+` (build metadata) needs escaping in a URL path.
                let vers = entry.vers.replace('+', "%2B");
                let url = format!(
                    "{}/{}/{}-{vers}.crate",
                    args.crates_download.trim_end_matches('/'),
                    entry.name,
                    entry.name,
                );
                let tmp = scratch.join(crate_rel(&entry.name, &entry.vers));
                download(
                    &client,
                    &url,
                    &tmp,
                    Some(&entry.cksum),
                    args.retries,
                    false,
                    &user_agent,
                )
                .await
                .with_context(|| {
                    format!("failed to download {} {} ({url})", entry.name, entry.vers)
                })?;
                let dst = pack_root
                    .join(pack_crates_dir())
                    .join(crate_rel(&entry.name, &entry.vers));
                fs::create_dir_all(dst.parent().unwrap())?;
                fs::rename(&tmp, &dst).or_else(|_| fs::copy(&tmp, &dst).map(|_| ()))?;
                Ok(())
            }
        })
        .buffer_unordered(args.threads.max(1))
        .collect()
        .await;
    let mut errors: Vec<String> = download_results
        .into_iter()
        .filter_map(|r| r.err().map(|e| format!("{e:#}")))
        .collect();
    if !errors.is_empty() {
        errors.sort();
        bail!(
            "failed to download {} crate(s): {}",
            errors.len(),
            errors.join("; ")
        );
    }

    // Index files: one per crate, entries ordered by version string.
    let mut grouped: BTreeMap<String, Vec<&Entry>> = BTreeMap::new();
    for entry in &entries {
        grouped.entry(entry.name.clone()).or_default().push(entry);
    }
    for (name, mut versions) in grouped {
        versions.sort_by(|a, b| a.vers.cmp(&b.vers));
        let mut contents = String::new();
        for entry in versions {
            contents.push_str(&to_string(entry)?);
            contents.push('\n');
        }
        let path = pack_root.join(pack_index_dir()).join(index_rel(&name));
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, contents)?;
    }
    Ok(entries.len())
}

// ---------------------------------------------------------------------
// Unpack side
// ---------------------------------------------------------------------

/// One verified crate version from a pack.
#[derive(Debug)]
pub(crate) struct PackedCrate {
    pub entry: Entry,
    /// Path of the `.crate` file, relative to the staging directory.
    pub staged: PathBuf,
}

/// Verify the `crates-pack/` part of a staged pack: every index file is
/// at the path its crate name maps to and holds valid entries, every
/// entry's `.crate` is in the pack and matches its `cksum`, and every
/// `.crate` is covered by an entry. Returns the verified crates and every
/// problem found (as `(path, message)`); the caller rejects the pack if
/// there are any problems.
pub(crate) fn verify_crates(
    staging: &Path,
    files: &[PathBuf],
) -> (Vec<PackedCrate>, Vec<(PathBuf, String)>) {
    let staged: HashSet<&Path> = files.iter().map(PathBuf::as_path).collect();
    let index_dir = pack_index_dir();
    let crates_dir = pack_crates_dir();
    let mut problems = Vec::new();
    let mut verified = Vec::new();
    let mut referenced: HashSet<PathBuf> = HashSet::new();

    for rel in files.iter().filter(|rel| rel.starts_with(&index_dir)) {
        let inner = rel.strip_prefix(&index_dir).unwrap_or(rel);
        let file_name = inner.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !is_valid_crate_name(file_name)
            || file_name != file_name.to_ascii_lowercase()
            || inner != index_rel(file_name)
        {
            problems.push((
                rel.clone(),
                format!(
                    "{}: not a valid crate index path (expected {}/<crate path>/<lowercase crate name>)",
                    rel.display(),
                    index_dir.display()
                ),
            ));
            continue;
        }
        let contents = match fs::read_to_string(staging.join(rel)) {
            Ok(c) => c,
            Err(e) => {
                problems.push((rel.clone(), format!("{}: unreadable ({e})", rel.display())));
                continue;
            }
        };
        let mut spelling: Option<String> = None;
        let mut versions: HashSet<String> = HashSet::new();
        for (i, line) in contents.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let at = format!("{} line {}", rel.display(), i + 1);
            let entry = match from_str::<Entry>(line) {
                Ok(e) => e,
                Err(e) => {
                    problems.push((rel.clone(), format!("{at}: invalid index entry ({e})")));
                    continue;
                }
            };
            if !is_valid_crate_name(&entry.name)
                || entry.name.to_ascii_lowercase() != file_name
                || !is_valid_crate_version(&entry.vers)
            {
                problems.push((
                    rel.clone(),
                    format!(
                        "{at}: invalid crate name/version {:?} {:?} for this index file",
                        entry.name, entry.vers
                    ),
                ));
                continue;
            }
            if spelling.get_or_insert_with(|| entry.name.clone()) != &entry.name {
                problems.push((
                    rel.clone(),
                    format!("{at}: crate name spelled differently than in the other entries"),
                ));
                continue;
            }
            if !versions.insert(entry.vers.clone()) {
                problems.push((
                    rel.clone(),
                    format!("{at}: duplicate version {}", entry.vers),
                ));
                continue;
            }
            if !is_sha256_hex(&entry.cksum) {
                problems.push((rel.clone(), format!("{at}: malformed cksum")));
                continue;
            }
            let crate_file = crates_dir.join(crate_rel(&entry.name, &entry.vers));
            referenced.insert(crate_file.clone());
            if !staged.contains(crate_file.as_path()) {
                problems.push((
                    crate_file.clone(),
                    format!(
                        "{}: listed in {} but missing from the pack",
                        crate_file.display(),
                        rel.display()
                    ),
                ));
                continue;
            }
            match sha256_file(&staging.join(&crate_file)) {
                Ok(actual) if actual == entry.cksum => verified.push(PackedCrate {
                    entry: normalize_entry(entry),
                    staged: crate_file,
                }),
                Ok(actual) => problems.push((
                    crate_file.clone(),
                    format!(
                        "{}: SHA-256 mismatch (expected {} from {}, got {actual})",
                        crate_file.display(),
                        entry.cksum,
                        rel.display()
                    ),
                )),
                Err(e) => problems.push((
                    crate_file.clone(),
                    format!("{}: unreadable ({e:#})", crate_file.display()),
                )),
            }
        }
    }

    for rel in files.iter().filter(|rel| is_crates_pack_path(rel)) {
        if rel.starts_with(&index_dir) || referenced.contains(rel) {
            continue;
        }
        let why = if rel.starts_with(&crates_dir) {
            "no checksum (not listed in any index file in the pack)"
        } else {
            "unexpected file (only index/ and crates/ are allowed under crates-pack/)"
        };
        problems.push((rel.clone(), format!("{}: {why}", rel.display())));
    }
    (verified, problems)
}

/// Packed crate versions that clash with what the registry already has
/// (same version with a different checksum, a different `.crate` already
/// on disk, or a look-alike crate name). Nothing was unpacked.
#[derive(Debug, Error)]
#[error(
    "crate(s) in this pack conflict with crates already in the registry (published versions \
     are immutable); nothing was unpacked: {}",
    .0.join("; ")
)]
pub struct CrateConflict(pub Vec<String>);

/// The index update for one crate.
#[derive(Debug)]
pub(crate) struct IndexUpdate {
    name: String,
    meta_path: PathBuf,
    previous: Option<String>,
    contents: String,
    /// `(staged source, destination)` of `.crate` files to move in.
    crate_files: Vec<(PathBuf, PathBuf)>,
    versions: Vec<String>,
}

/// What merging a pack's crates into the registry will do.
#[derive(Debug, Default)]
pub(crate) struct CratePlan {
    updates: Vec<IndexUpdate>,
    /// Crate versions already in the registry with the same checksum.
    pub skipped: usize,
}

impl CratePlan {
    /// Number of crate versions this plan adds.
    pub fn new_versions(&self) -> usize {
        self.updates.iter().map(|u| u.versions.len()).sum()
    }

    pub fn meta_paths(&self) -> Vec<PathBuf> {
        self.updates.iter().map(|u| u.meta_path.clone()).collect()
    }

    pub fn commit_message(&self) -> String {
        let mut names: Vec<String> = self
            .updates
            .iter()
            .flat_map(|u| u.versions.iter().map(move |v| format!("{} {v}", u.name)))
            .collect();
        names.sort();
        let total = names.len();
        if total > 20 {
            names.truncate(20);
            names.push(format!("and {} more", total - 20));
        }
        format!(
            "Unpack {total} crate version(s) from pack file: {}",
            names.join(", ")
        )
    }
}

fn read_index_lines(path: &Path, contents: &str) -> Result<Vec<Entry>> {
    contents
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(from_str::<Entry>)
        .collect::<std::result::Result<_, _>>()
        .with_context(|| format!("failed to parse index file {}", path.display()))
}

/// Decide, under the publish lock, what merging `crates` into the
/// registry means: new versions are added, versions already present with
/// the same checksum are skipped, anything else is a [`CrateConflict`].
/// Touches nothing.
pub(crate) fn plan_crates(
    staging: &Path,
    index_root: &Path,
    crates_folder: &Path,
    crates: Vec<PackedCrate>,
) -> Result<CratePlan> {
    let mut by_name: BTreeMap<String, Vec<PackedCrate>> = BTreeMap::new();
    for packed in crates {
        by_name
            .entry(packed.entry.name.clone())
            .or_default()
            .push(packed);
    }

    let mut plan = CratePlan::default();
    let mut conflicts = Vec::new();
    // Look-alikes within the pack itself (e.g. `foo-bar` and `foo_bar`):
    // they'd land in different index files, which publish forbids (#48).
    let mut spellings: HashMap<String, String> = HashMap::new();
    for (name, mut packed) in by_name {
        packed.sort_by(|a, b| a.entry.vers.cmp(&b.entry.vers));
        let first = spellings
            .entry(normalized_crate_name(&name))
            .or_insert_with(|| name.clone());
        if *first != name {
            conflicts.push(format!(
                "the pack carries both crate '{first}' and its look-alike '{name}' (names are \
                 compared case-insensitively and with '-' and '_' treated as equal)"
            ));
            continue;
        }
        if let Some(existing) = find_conflicting_crate(index_root, &name)? {
            conflicts.push(format!(
                "crate '{name}' conflicts with existing crate '{existing}' (names are compared \
                 case-insensitively and with '-' and '_' treated as equal)"
            ));
            continue;
        }
        let meta_path = index_root.join(index_rel(&name));
        let previous = match fs::read_to_string(&meta_path) {
            Ok(c) => Some(c),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => {
                return Err(e).with_context(|| format!("failed to read {}", meta_path.display()))
            }
        };
        let existing = match &previous {
            Some(c) => read_index_lines(&meta_path, c)?,
            None => Vec::new(),
        };

        let mut new_lines = Vec::new();
        let mut crate_files = Vec::new();
        let mut versions = Vec::new();
        for p in packed {
            let entry = p.entry;
            if let Some(have) = existing.iter().find(|e| e.vers == entry.vers) {
                if have.cksum.eq_ignore_ascii_case(&entry.cksum) {
                    plan.skipped += 1;
                } else {
                    conflicts.push(format!(
                        "{name} {} is already in the registry with a different checksum \
                         (registry {}, pack {})",
                        entry.vers, have.cksum, entry.cksum
                    ));
                }
                continue;
            }
            let dst = crates_folder.join(crate_rel(&name, &entry.vers));
            match fs::symlink_metadata(&dst) {
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    crate_files.push((staging.join(&p.staged), dst));
                }
                // A leftover identical `.crate` without index entry: reuse it.
                Ok(meta) if meta.is_file() && sha256_file(&dst)? == entry.cksum => {}
                Ok(_) => {
                    conflicts.push(format!(
                        "{name} {}: a different file already exists at {} and is not \
                         overwritten",
                        entry.vers,
                        dst.display()
                    ));
                    continue;
                }
                Err(e) => {
                    return Err(e).with_context(|| format!("failed to stat {}", dst.display()))
                }
            }
            versions.push(entry.vers.clone());
            new_lines.push(to_string(&entry)?);
        }
        if new_lines.is_empty() {
            continue;
        }
        // Existing lines are kept unchanged; new ones are appended (one
        // entry per line, no trailing newline, like publish writes).
        let mut contents = previous
            .as_deref()
            .map(|p| p.trim_end_matches('\n').to_string())
            .unwrap_or_default();
        for line in new_lines {
            if !contents.is_empty() {
                contents.push('\n');
            }
            contents.push_str(&line);
        }
        plan.updates.push(IndexUpdate {
            name,
            meta_path,
            previous,
            contents,
            crate_files,
            versions,
        });
    }
    if !conflicts.is_empty() {
        return Err(CrateConflict(conflicts).into());
    }
    Ok(plan)
}

/// Undo the file system changes of the first `applied` updates (and the
/// `.crate` files listed in `written`). Best effort, like publish's
/// rollback.
fn rollback_updates(
    plan: &CratePlan,
    applied: usize,
    written: &[PathBuf],
    index_root: &Path,
    crates_folder: &Path,
) {
    for update in plan.updates.iter().take(applied) {
        rollback_publish(&update.meta_path, update.previous.as_deref(), None);
        if let Some(dir) = update.meta_path.parent() {
            remove_empty_dirs(dir, index_root);
        }
    }
    for file in written {
        match fs::remove_file(file) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                warn!("failed to remove {} during rollback: {e}", file.display())
            }
            _ => {}
        }
        if let Some(dir) = file.parent() {
            remove_empty_dirs(dir, crates_folder);
        }
    }
}

/// Move `src` to `dst` in a single step, failing (instead of replacing
/// it) if `dst` appeared since it was planned, e.g. written by another
/// process: a hard link refuses to replace an existing file. Across
/// filesystems, copy into a temp file next to `dst` and persist that
/// without clobbering.
fn move_file_noclobber(src: &Path, dst: &Path) -> Result<()> {
    match fs::hard_link(src, dst) {
        Ok(()) => {
            let _ = fs::remove_file(src);
            return Ok(());
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            bail!("{} already exists and is not overwritten", dst.display())
        }
        Err(_) => {}
    }
    let dir = dst
        .parent()
        .ok_or_else(|| anyhow!("no parent for {}", dst.display()))?;
    let mut tmp = tempfile::Builder::new().prefix(".tmp-").tempfile_in(dir)?;
    std::io::copy(&mut fs::File::open(src)?, tmp.as_file_mut())?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(dst)
        .map_err(|e| e.error)
        .with_context(|| format!("{} already exists or cannot be written", dst.display()))?;
    Ok(())
}

/// Apply `plan` to the working tree: move the new `.crate` files in
/// first (so the index never refers to a missing crate), then atomically
/// rewrite each index file. On failure everything written so far is
/// rolled back. The caller commits the index files afterwards and calls
/// [`rollback_crates`] if that fails.
pub(crate) fn write_crates(
    plan: &CratePlan,
    index_root: &Path,
    crates_folder: &Path,
) -> Result<()> {
    let mut written = Vec::new();
    let mut applied = 0;
    let result = (|| -> Result<()> {
        for update in &plan.updates {
            for (src, dst) in &update.crate_files {
                let dir = dst.parent().expect("crate path has a parent");
                fs::create_dir_all(dir)
                    .with_context(|| format!("failed to create directory {}", dir.display()))?;
                move_file_noclobber(src, dst)
                    .with_context(|| format!("failed to write crate file {}", dst.display()))?;
                written.push(dst.clone());
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(dst, fs::Permissions::from_mode(0o644))?;
                }
            }
        }
        for update in &plan.updates {
            let dir = update.meta_path.parent().expect("index path has a parent");
            fs::create_dir_all(dir)
                .with_context(|| format!("failed to create directory {}", dir.display()))?;
            applied += 1;
            write_file_atomically(&update.meta_path, update.contents.as_bytes())?;
        }
        Ok(())
    })();
    if result.is_err() {
        rollback_updates(plan, applied, &written, index_root, crates_folder);
    }
    result
}

/// Undo a fully applied [`write_crates`] (the git commit failed).
pub(crate) fn rollback_crates(plan: &CratePlan, index_root: &Path, crates_folder: &Path) {
    let written: Vec<PathBuf> = plan
        .updates
        .iter()
        .flat_map(|u| u.crate_files.iter().map(|(_, dst)| dst.clone()))
        .collect();
    rollback_updates(
        plan,
        plan.updates.len(),
        &written,
        index_root,
        crates_folder,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCK_V3: &str = r#"
version = 3

[[package]]
name = "app"
version = "0.1.0"
dependencies = ["serde", "local-dep", "git-dep"]

[[package]]
name = "local-dep"
version = "0.2.0"

[[package]]
name = "git-dep"
version = "1.0.0"
source = "git+https://github.com/example/git-dep#0123456789abcdef"

[[package]]
name = "serde"
version = "1.0.190"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "91d3c334ca1ee894a2c6f6ad698fe8c435b76d504b13d436f0685d648d6d96f7"

[[package]]
name = "Inflector"
version = "0.11.4"
source = "sparse+https://index.crates.io/"
checksum = "FE438C63458706E03479442743BAAE6C88256498E6431708F6DFC520A26515D3"

[[package]]
name = "private"
version = "1.0.0"
source = "registry+https://my-registry.example.org/index"
"#;

    #[test]
    fn lockfile_keeps_crates_io_and_skips_the_rest() {
        let locked = parse_lockfile(LOCK_V3).unwrap();
        let got: Vec<(&str, &str, Option<&str>)> = locked
            .crates
            .iter()
            .map(|c| (c.name.as_str(), c.vers.as_str(), c.checksum.as_deref()))
            .collect();
        assert_eq!(
            got,
            vec![
                (
                    "serde",
                    "1.0.190",
                    Some("91d3c334ca1ee894a2c6f6ad698fe8c435b76d504b13d436f0685d648d6d96f7")
                ),
                (
                    "Inflector",
                    "0.11.4",
                    Some("fe438c63458706e03479442743baae6c88256498e6431708f6dfc520a26515d3")
                ),
            ]
        );
        assert_eq!(locked.skipped.len(), 4, "{:?}", locked.skipped);
        assert!(locked
            .skipped
            .iter()
            .any(|s| s.contains("git-dep") && s.contains("git")));
        assert!(locked.skipped.iter().any(|s| s.starts_with("local-dep")));
        assert!(locked.skipped.iter().any(|s| s.starts_with("private")));
    }

    #[test]
    fn lockfile_v1_checksums_from_metadata() {
        let lock = r#"
[[package]]
name = "libc"
version = "0.2.40"
source = "registry+https://github.com/rust-lang/crates.io-index"

[metadata]
"checksum libc 0.2.40 (registry+https://github.com/rust-lang/crates.io-index)" = "6fd41f331ac7c5b8ac259b8bf82c75c0fb2e469bbf37d2becbba9a6a2221965b"
"#;
        let locked = parse_lockfile(lock).unwrap();
        assert_eq!(locked.crates.len(), 1);
        assert_eq!(
            locked.crates[0].checksum.as_deref(),
            Some("6fd41f331ac7c5b8ac259b8bf82c75c0fb2e469bbf37d2becbba9a6a2221965b")
        );
    }

    #[test]
    fn lockfile_rejects_malformed_input() {
        assert!(parse_lockfile("not [ toml").is_err());
        let traversal = r#"
[[package]]
name = "../evil"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#;
        assert!(parse_lockfile(traversal).is_err());
        let bad_sum = r#"
[[package]]
name = "a"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "nothex"
"#;
        assert!(parse_lockfile(bad_sum).is_err());
        assert!(parse_lockfile("").unwrap().crates.is_empty());
    }

    #[test]
    fn crate_spec_parsing() {
        let c = parse_crate_spec("serde@1.0.190").unwrap();
        assert_eq!((c.name.as_str(), c.vers.as_str()), ("serde", "1.0.190"));
        assert!(parse_crate_spec("serde").is_err());
        assert!(parse_crate_spec("../x@1.0.0").is_err());
        assert!(parse_crate_spec("x@../../1").is_err());
    }

    #[test]
    fn normalize_moves_namespaced_features_to_features2() {
        let line = r#"{"name":"a","vers":"1.0.0","deps":[],"cksum":"00","features":{"std":[],"serde":["dep:serde"]},"yanked":false,"links":null,"rust_version":" "}"#;
        let entry = normalize_entry(from_str(line).unwrap());
        assert_eq!(entry.v, Some(2));
        assert_eq!(entry.features.keys().collect::<Vec<_>>(), ["std"]);
        assert_eq!(
            entry.features2.unwrap().keys().collect::<Vec<_>>(),
            ["serde"]
        );
        assert_eq!(entry.rust_version, None);
    }

    #[test]
    fn look_alikes_within_one_pack_conflict() {
        let work = TempDir::new().unwrap();
        let packed = |name: &str| {
            PackedCrate {
            entry: from_str(&format!(
                r#"{{"name":"{name}","vers":"1.0.0","deps":[],"cksum":"{}","features":{{}},"yanked":false,"links":null}}"#,
                "0".repeat(64)
            ))
            .unwrap(),
            staged: PathBuf::from("unused"),
        }
        };
        let err = plan_crates(
            work.path(),
            &work.path().join("index"),
            &work.path().join("crates"),
            vec![packed("foo-bar"), packed("foo_bar")],
        )
        .unwrap_err();
        let conflict = err.downcast_ref::<CrateConflict>().expect("CrateConflict");
        assert_eq!(conflict.0.len(), 1, "{conflict}");
        assert!(conflict.0[0].contains("look-alike"), "{conflict}");
    }

    #[test]
    fn noclobber_move_never_replaces_a_file() {
        let dir = TempDir::new().unwrap();
        let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
        fs::write(&src, "new").unwrap();
        fs::write(&dst, "old").unwrap();
        assert!(move_file_noclobber(&src, &dst).is_err());
        assert_eq!(fs::read_to_string(&dst).unwrap(), "old");
        fs::remove_file(&dst).unwrap();
        move_file_noclobber(&src, &dst).unwrap();
        assert_eq!(fs::read_to_string(&dst).unwrap(), "new");
        assert!(!src.exists());
    }

    // ---- pack side, against a mock crates.io ----

    use crate::cli::{Cli, Commands};
    use clap::Parser as _;
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// path -> responses (the last one repeats).
    type Routes = Arc<Mutex<HashMap<String, Vec<(u16, Vec<u8>)>>>>;

    /// A minimal HTTP/1.1 server answering GETs from `routes` (404
    /// otherwise). Returns its base URL and a request counter.
    async fn mock_server(routes: Routes) -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let routes = routes.clone();
                let counter = counter.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    counter.fetch_add(1, Ordering::SeqCst);
                    let head = String::from_utf8_lossy(&buf).to_string();
                    let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let (status, body) = {
                        let mut routes = routes.lock().unwrap();
                        match routes.get_mut(&path) {
                            Some(responses) if responses.len() > 1 => responses.remove(0),
                            Some(responses) => responses[0].clone(),
                            None => (404, b"not found".to_vec()),
                        }
                    };
                    let head = format!(
                        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (format!("http://{addr}"), hits)
    }

    fn sha(data: &[u8]) -> String {
        format!("{:x}", Sha256::digest(data))
    }

    fn pack_args(extra: &[&str]) -> PackArgs {
        let mut argv = vec!["crates-registry", "pack"];
        argv.extend_from_slice(extra);
        match Cli::try_parse_from(argv).unwrap().command {
            Commands::Pack(a) => a,
            _ => unreachable!(),
        }
    }

    /// Mock crates.io with `serde` 1.0.0/1.0.1 and `Inflector` 0.11.4.
    /// The first download of serde 1.0.1 is corrupt (exercises retries).
    async fn mock_crates_io() -> (String, Arc<AtomicUsize>) {
        let serde_100 = b"serde 1.0.0 crate".to_vec();
        let serde_101 = b"serde 1.0.1 crate".to_vec();
        let inflector = b"inflector crate".to_vec();
        let serde_index = format!(
            "{}\n{}\n",
            serde_json::json!({"name":"serde","vers":"1.0.0","deps":[],"cksum":sha(&serde_100),
                "features":{},"yanked":false,"links":null}),
            serde_json::json!({"name":"serde","vers":"1.0.1","deps":[{"name":"serde_derive",
                "req":"^1","features":[],"optional":true,"default_features":true,"target":null,
                "kind":"normal"}],"cksum":sha(&serde_101),"features":{"std":[]},
                "features2":{"derive":["dep:serde_derive"]},"v":2,"yanked":false,"links":null,
                "rust_version":"1.31","pubtime":"2024-01-01T00:00:00Z"}),
        );
        let inflector_index = format!(
            "{}\n",
            serde_json::json!({"name":"Inflector","vers":"0.11.4","deps":[],
                "cksum":sha(&inflector),"features":{},"yanked":false,"links":null})
        );
        let mut routes = HashMap::new();
        routes.insert(
            "/index/se/rd/serde".to_string(),
            vec![(200, serde_index.into_bytes())],
        );
        routes.insert(
            "/index/in/fl/inflector".to_string(),
            vec![(200, inflector_index.into_bytes())],
        );
        routes.insert(
            "/dl/serde/serde-1.0.0.crate".to_string(),
            vec![(200, serde_100)],
        );
        routes.insert(
            "/dl/serde/serde-1.0.1.crate".to_string(),
            vec![(200, b"truncated".to_vec()), (200, serde_101)],
        );
        routes.insert(
            "/dl/Inflector/Inflector-0.11.4.crate".to_string(),
            vec![(200, inflector)],
        );
        mock_server(Arc::new(Mutex::new(routes))).await
    }

    #[tokio::test]
    async fn pack_from_lockfile_then_unpack() {
        let (base, _) = mock_crates_io().await;
        let work = TempDir::new().unwrap();
        let lockfile = work.path().join("Cargo.lock");
        fs::write(
            &lockfile,
            format!(
                r#"
version = 3

[[package]]
name = "app"
version = "0.1.0"

[[package]]
name = "serde"
version = "1.0.1"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "{}"

[[package]]
name = "Inflector"
version = "0.11.4"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "gitdep"
version = "0.1.0"
source = "git+https://example.org/gitdep#abc"
"#,
                sha(b"serde 1.0.1 crate")
            ),
        )
        .unwrap();
        let pack_file = work.path().join("pack.tar");
        let index_url = format!("{base}/index");
        let dl_url = format!("{base}/dl");
        crate::pack::pack(pack_args(&[
            "--pack-file",
            pack_file.to_str().unwrap(),
            "--no-toolchains",
            "--crates-lockfile",
            lockfile.to_str().unwrap(),
            "--crates",
            "serde@1.0.0",
            "--crates-index",
            &index_url,
            "--crates-download",
            &dl_url,
            "--retries",
            "2",
        ]))
        .await
        .unwrap();

        // Exactly the crates-pack layout, no download leftovers.
        let mut names: Vec<String> = tar::Archive::new(fs::File::open(&pack_file).unwrap())
            .entries()
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.header().entry_type().is_file())
            .map(|e| e.path().unwrap().to_string_lossy().into_owned())
            .map(|p| p.trim_start_matches("./").to_string())
            .collect();
        // The manifest (#107) is the last entry.
        assert_eq!(names.pop().unwrap(), "pack-manifest.json");
        names.sort();
        assert_eq!(
            names,
            [
                "crates-pack/crates/in/fl/inflector-0.11.4.crate",
                "crates-pack/crates/se/rd/serde-1.0.0.crate",
                "crates-pack/crates/se/rd/serde-1.0.1.crate",
                "crates-pack/index/in/fl/inflector",
                "crates-pack/index/se/rd/serde",
            ]
        );

        let root = TempDir::new().unwrap();
        crate::pack::unpack(&pack_file, root.path()).await.unwrap();
        assert_eq!(
            fs::read(root.path().join("crates/se/rd/serde-1.0.1.crate")).unwrap(),
            b"serde 1.0.1 crate"
        );
        let index = fs::read_to_string(root.path().join("index/se/rd/serde")).unwrap();
        let lines: Vec<serde_json::Value> = index
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1]["vers"], "1.0.1");
        assert_eq!(lines[1]["v"], 2);
        assert_eq!(lines[1]["features2"]["derive"][0], "dep:serde_derive");
        assert_eq!(lines[1]["rust_version"], "1.31");
        assert_eq!(lines[1]["deps"][0]["name"], "serde_derive");
        let inflector = fs::read_to_string(root.path().join("index/in/fl/inflector")).unwrap();
        assert!(inflector.contains("\"name\":\"Inflector\""), "{inflector}");
    }

    #[tokio::test]
    async fn pack_fails_on_lockfile_checksum_mismatch_or_unknown_crate() {
        let (base, _) = mock_crates_io().await;
        let work = TempDir::new().unwrap();
        let lockfile = work.path().join("Cargo.lock");
        fs::write(
            &lockfile,
            format!(
                "[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\n\
                 source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
                 checksum = \"{}\"\n",
                "0".repeat(64)
            ),
        )
        .unwrap();
        let pack_file = work.path().join("pack.tar");
        let index_url = format!("{base}/index");
        let dl_url = format!("{base}/dl");
        let run = |extra: Vec<String>| {
            let mut args: Vec<String> = [
                "--pack-file",
                pack_file.to_str().unwrap(),
                "--no-toolchains",
                "--crates-index",
                &index_url,
                "--crates-download",
                &dl_url,
                "--retries",
                "0",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            args.extend(extra);
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            crate::pack::pack(pack_args(&refs))
        };
        let err = run(vec![
            "--crates-lockfile".into(),
            lockfile.to_str().unwrap().into(),
        ])
        .await
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("does not match the index"),
            "{err:#}"
        );

        let err = run(vec!["--crates".into(), "nope@1.0.0".into()])
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("crate nope not found"),
            "{err:#}"
        );

        let err = run(vec!["--crates".into(), "serde@9.9.9".into()])
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("version 9.9.9"), "{err:#}");

        // A download that never matches the index checksum fails the pack.
        let err = run(vec!["--crates".into(), "serde@1.0.1".into()])
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("failed to download"), "{err:#}");

        let err = run(vec![]).await.unwrap_err();
        assert!(
            err.to_string().contains("--no-toolchains needs crates"),
            "{err}"
        );
    }
}
