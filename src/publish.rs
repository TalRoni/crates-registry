use std::collections::BTreeMap;
use std::convert::TryInto as _;
use std::fmt::Display;
use std::fmt::Formatter;
use std::fmt::Result as FmtResult;
use std::fs::create_dir_all;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::mem::size_of;
use std::ops::Deref as _;
use std::path::Path;
use std::path::PathBuf;
use std::slice::from_ref as slice_from_ref;
use std::str::from_utf8 as str_from_utf8;
use std::sync::Arc;

use anyhow::ensure;
use anyhow::Context as _;
use anyhow::Result;

use serde_json::to_string;
use sha2::Digest as _;
use sha2::Sha256;

use serde::Deserialize;
use serde::Serialize;
use serde_json::from_slice;

use tracing::warn;

use warp::hyper::body::Bytes;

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
}

impl From<(MetaData, &[u8])> for Entry {
    fn from(source: (MetaData, &[u8])) -> Self {
        let (metadata, data) = source;

        Self {
            name: metadata.name,
            vers: metadata.vers,
            deps: metadata
                .deps
                .into_iter()
                .map(crate::index::Dep::from)
                .collect(),
            cksum: format!("{:x}", Sha256::digest(data)),
            features: metadata.features,
            yanked: false,
            links: metadata.links,
        }
    }
}

/// Craft the file name for a crate named `name` in version `version`.
pub fn crate_file_name(name: &str, version: &str) -> String {
    format!("{}-{}.crate", name, version)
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
    // TODO: For some reason the value is not in network byte order (big
    //       endian). It's not clear whether it's unconditionally in
    //       little endian or always in host byte order, though.
    let value = u32::from_ne_bytes(value.deref().try_into().unwrap());
    Ok(value)
}

/// Extract and parse the JSON metadata of a publish request from a `Bytes` object.
fn parse_metadata(bytes: &mut Bytes, json_length: usize) -> Result<MetaData> {
    ensure!(bytes.len() >= json_length, "insufficient data in body");
    let json_body = bytes.split_to(json_length);
    let metadata = from_slice::<MetaData>(&json_body).context("failed to parse JSON metadata")?;
    Ok(metadata)
}

/// Infer the path to a crate inside the index from its name.
pub fn crate_path(name: &str) -> PathBuf {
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

/// PUT handler for the `/api/v1/crates/new` endpoint.
// TODO: We may want to rollback earlier changes if we error out
//       somewhere in the middle.
// Note that in here we leak paths in errors. Right now that's by
// design, but if we ever were to change our security model and assume
// bad-faith actors attempting to publish and do other things, that may
// not be so wise.
pub async fn publish_crate(mut body: Bytes, index: Arc<Index>, crates_folder: &Path) -> Result<()> {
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

    let crate_meta_dir = index.root().join(crate_path(&crate_name));
    create_dir_all(&crate_meta_dir)
        .with_context(|| format!("failed to create directory {}", crate_meta_dir.display()))?;

    let crate_length = parse_u32(&mut body)
        .context("failed to read crate length")?
        .try_into()
        .unwrap();

    // TODO: We may want to sanitize `metadata.vers` somewhat.
    let data = read_crate(&mut body, crate_length).context("failed to read crate data")?;
    let crate_meta_path = crate_meta_dir.join(&crate_name);
    let entry = Entry::from((metadata, data.deref()));

    if crate_meta_path.exists() {
        let mut entries: Entries = std::fs::read_to_string(&crate_meta_path)?.try_into()?;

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
        std::fs::write(&crate_meta_path, TryInto::<String>::try_into(entries)?)?;
    } else {
        std::fs::write(&crate_meta_path, to_string(&entry)?)?;
    }

    let crate_file_name = crate_file_name(&crate_name, &crate_vers);
    let crate_dir = crates_folder.join(crate_path(&crate_name));
    create_dir_all(&crate_dir)
        .with_context(|| format!("failed to create directory {}", crate_dir.display()))?;

    let crate_path = crate_dir.join(crate_file_name);
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&crate_path)
        .with_context(|| format!("failed to create crate file {}", crate_path.display()))?;

    file.write(&data)
        .with_context(|| format!("failed to write to crate file {}", crate_path.display()))?;

    index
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
        })?;

    if !body.is_empty() {
        warn!("body has {} bytes left", body.len());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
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

    #[test]
    fn crate_path_construction() {
        assert_eq!(&crate_path("r"), Path::new("1"));
        assert_eq!(&crate_path("xy"), Path::new("2"));
        assert_eq!(&crate_path("abc"), Path::new("3/a"));
        assert_eq!(&crate_path("abcd"), Path::new("ab/cd"));
        assert_eq!(&crate_path("ydasdayusiy"), Path::new("yd/as"));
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
}
