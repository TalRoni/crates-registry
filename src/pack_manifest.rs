//! The pack-level manifest (#107): the path and SHA-256 of every file in a
//! pack, written by `pack` as the last tar entry.
//!
//! A pack cut off at a tar entry boundary extracts without an error. The
//! manifest is what makes that visible: it is lost first, and if it is
//! there, it names every file that should be as well. It detects corruption,
//! not tampering: whoever can change a pack can rewrite the manifest too.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use anyhow::{anyhow, ensure, Result};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::pack::sha256_file;

/// Name of the manifest in the root of a pack. It is never copied into the
/// registry.
pub(crate) const PACK_MANIFEST: &str = "pack-manifest.json";

/// Version of the manifest's layout.
const FORMAT: u32 = 1;

/// Upper bound on the manifest's size, as it is parsed in memory. Enough for
/// more than 80,000 files.
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
struct PackManifest {
    format: u32,
    /// `/`-separated path in the pack -> SHA-256 as lowercase hex.
    files: BTreeMap<String, String>,
}

/// The part of a manifest that is the same in every format.
#[derive(Deserialize)]
struct ManifestFormat {
    format: u32,
}

/// The manifest's name for `rel`, or `None` if it can't be represented (a
/// path that isn't UTF-8, which `pack` never writes).
fn manifest_key(rel: &Path) -> Option<String> {
    let parts: Option<Vec<&str>> = rel
        .components()
        .map(|c| match c {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect();
    parts.map(|parts| parts.join("/"))
}

/// The serialized manifest for `files`, given relative to `dir` (blocking).
pub(crate) fn build_manifest(dir: &Path, files: &[PathBuf]) -> Result<Vec<u8>> {
    let mut manifest = PackManifest {
        format: FORMAT,
        files: BTreeMap::new(),
    };
    for rel in files {
        let key = manifest_key(rel)
            .ok_or_else(|| anyhow!("cannot pack {}: invalid file name", rel.display()))?;
        manifest.files.insert(key, sha256_file(&dir.join(rel))?);
    }
    let data = serde_json::to_vec_pretty(&manifest)?;
    ensure!(
        data.len() as u64 <= MAX_MANIFEST_BYTES,
        "too many files for one pack: {PACK_MANIFEST} would be larger than {MAX_MANIFEST_BYTES} bytes"
    );
    Ok(data)
}

/// Read the manifest at `path`. `Ok(None)` if there is none; `Err` holds a
/// description of why it is unusable.
fn read_manifest(path: &Path) -> std::result::Result<Option<PackManifest>, String> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("unreadable ({e})")),
    };
    let mut data = Vec::new();
    file.take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|e| format!("unreadable ({e})"))?;
    if data.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(format!("larger than {MAX_MANIFEST_BYTES} bytes"));
    }
    // The format first: the rest may look different in another one.
    let ManifestFormat { format } =
        serde_json::from_slice(&data).map_err(|e| format!("malformed ({e})"))?;
    if format != FORMAT {
        return Err(format!(
            "unsupported format {format} (this release reads format {FORMAT}; the pack may have \
             been made by a newer one)"
        ));
    }
    serde_json::from_slice(&data)
        .map(Some)
        .map_err(|e| format!("malformed ({e})"))
}

/// Outcome of [`verify_manifest`].
#[derive(Default)]
pub(crate) struct ManifestCheck {
    /// `(path, message)` for every problem. Problems with the manifest
    /// itself have an empty path, so that they sort first.
    pub(crate) problems: Vec<(PathBuf, String)>,
    /// SHA-256 of the files hashed here, so that they aren't hashed twice.
    pub(crate) digests: HashMap<PathBuf, String>,
}

/// Compare the staged `files` (all of the pack except the manifest) with the
/// manifest in `staging` (blocking). Paths from the manifest are only
/// compared with `files`, never opened.
///
/// A missing manifest is a problem unless `allow_missing`; one that is there
/// is always enforced.
pub(crate) fn verify_manifest(
    staging: &Path,
    files: &[PathBuf],
    allow_missing: bool,
) -> ManifestCheck {
    let mut check = ManifestCheck::default();
    let manifest = match read_manifest(&staging.join(PACK_MANIFEST)) {
        Ok(Some(manifest)) => manifest,
        Ok(None) if allow_missing => {
            warn!(
                "The pack file has no {PACK_MANIFEST}: files missing from it may go unnoticed \
                 (--allow-missing-manifest)"
            );
            return check;
        }
        Ok(None) => {
            check.problems.push((
                PathBuf::new(),
                format!(
                    "{PACK_MANIFEST}: missing from the pack, so the pack was cut off or was made \
                     by an older release of crates-registry. If it is a complete pack from an \
                     older release, allow it with --allow-missing-manifest (an option of both \
                     `unpack` and `serve`)"
                ),
            ));
            return check;
        }
        Err(why) => {
            check
                .problems
                .push((PathBuf::new(), format!("{PACK_MANIFEST}: {why}")));
            return check;
        }
    };

    let mut found: HashSet<String> = HashSet::new();
    for rel in files {
        let listed = manifest_key(rel).and_then(|key| {
            let hash = manifest.files.get(&key)?;
            found.insert(key);
            Some(hash)
        });
        let Some(expected) = listed else {
            check.problems.push((
                rel.clone(),
                format!("{}: not listed in {PACK_MANIFEST}", rel.display()),
            ));
            continue;
        };
        match sha256_file(&staging.join(rel)) {
            Ok(actual) => {
                if !expected.eq_ignore_ascii_case(&actual) {
                    check.problems.push((
                        rel.clone(),
                        format!(
                            "{}: SHA-256 mismatch (expected {expected} from {PACK_MANIFEST}, \
                             got {actual})",
                            rel.display()
                        ),
                    ));
                }
                check.digests.insert(rel.clone(), actual);
            }
            Err(e) => check.problems.push((
                rel.clone(),
                format!("{}: unreadable ({e:#})", rel.display()),
            )),
        }
    }
    for key in manifest.files.keys().filter(|key| !found.contains(*key)) {
        check.problems.push((
            PathBuf::from(key),
            format!("{key}: listed in {PACK_MANIFEST} but missing from the pack"),
        ));
    }
    check
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn dir_with(files: &[(&str, &str)]) -> (TempDir, Vec<PathBuf>) {
        let dir = TempDir::new().unwrap();
        for (rel, content) in files {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        let rels = files.iter().map(|(rel, _)| PathBuf::from(rel)).collect();
        (dir, rels)
    }

    fn messages(dir: &TempDir, files: &[PathBuf], allow_missing: bool) -> Vec<String> {
        verify_manifest(dir.path(), files, allow_missing)
            .problems
            .into_iter()
            .map(|(_, message)| message)
            .collect()
    }

    #[test]
    fn built_manifest_verifies() {
        let (dir, files) = dir_with(&[("dist/a", "a"), ("mirror-x-history.toml", "h")]);
        let data = build_manifest(dir.path(), &files).unwrap();
        fs::write(dir.path().join(PACK_MANIFEST), &data).unwrap();
        let check = verify_manifest(dir.path(), &files, false);
        assert!(check.problems.is_empty(), "{:?}", check.problems);
        assert_eq!(check.digests.len(), 2);

        let json: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(json["format"], 1);
        // SHA-256 of "a".
        assert_eq!(
            json["files"]["dist/a"],
            "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb"
        );
    }

    #[test]
    fn every_difference_is_reported() {
        let (dir, files) = dir_with(&[("dist/a", "a"), ("dist/b", "b"), ("dist/c", "c")]);
        let data = build_manifest(dir.path(), &files).unwrap();
        fs::write(dir.path().join(PACK_MANIFEST), data).unwrap();
        fs::write(dir.path().join("dist/a"), "A").unwrap();
        fs::write(dir.path().join("dist/new"), "n").unwrap();
        let found: Vec<PathBuf> = ["dist/a", "dist/c", "dist/new"].map(PathBuf::from).into();
        // `allow_missing` doesn't weaken the check of a manifest that is there.
        for allow_missing in [false, true] {
            let messages = messages(&dir, &found, allow_missing);
            assert_eq!(messages.len(), 3, "{messages:?}");
            assert!(messages[0].starts_with("dist/a: SHA-256 mismatch"));
            assert!(messages[1].starts_with("dist/new: not listed"));
            assert!(messages[2].starts_with("dist/b: listed in"));
        }
    }

    #[test]
    fn unusable_manifests_are_rejected() {
        let (dir, files) = dir_with(&[("dist/a", "a")]);
        let path = dir.path().join(PACK_MANIFEST);
        let valid = build_manifest(dir.path(), &files).unwrap();
        let cases: [(&[u8], &str); 5] = [
            (b"", "malformed"),
            (&valid[..valid.len() / 2], "malformed"),
            (b"{\"format\": 1}", "malformed"),
            (b"{\"format\": 2, \"files\": []}", "unsupported format 2"),
            (
                &vec![b' '; MAX_MANIFEST_BYTES as usize + 1],
                "larger than 16777216 bytes",
            ),
        ];
        for (data, expected) in cases {
            fs::write(&path, data).unwrap();
            for allow_missing in [false, true] {
                let messages = messages(&dir, &files, allow_missing);
                assert_eq!(messages.len(), 1, "{messages:?}");
                assert!(messages[0].contains(expected), "{messages:?}");
            }
        }
    }

    #[test]
    fn missing_manifest_needs_the_flag() {
        let (dir, files) = dir_with(&[("dist/a", "a")]);
        let rejected = messages(&dir, &files, false);
        assert_eq!(rejected.len(), 1, "{rejected:?}");
        assert!(rejected[0].contains("--allow-missing-manifest"));
        assert!(messages(&dir, &files, true).is_empty());
    }
}
