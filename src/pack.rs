use std::{fs::File, path::Path, path::PathBuf};

use anyhow::Result;
use tar::Archive;
use tempfile::TempDir;
use tracing::{debug, info};

use crate::{
    cli::PackArgs,
    rustup::{download_latest, download_pinned_rust_version},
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

/// Synchronous, blocking implementation of the unpack. Kept separate from
/// `unpack()` so it can be run on a blocking thread pool via
/// `tokio::task::spawn_blocking` instead of blocking the async executor.
fn unpack_blocking(packed_file: &Path, root_registry: &Path) -> Result<()> {
    let tar_file = File::open(packed_file)?;
    // let enc = GzEncoder::new(tar_gz, Compression::none());
    let mut archive = Archive::new(tar_file);
    // TODO: handle history channel files if needed
    archive.unpack(root_registry)?;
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
                .append_path_with_name(&file_path, "hello.txt")
                .unwrap();
            builder.finish().unwrap();
        }

        unpack(&pack_file_path, dest_dir.path())
            .await
            .expect("unpack should succeed");

        let extracted = dest_dir.path().join("hello.txt");
        assert!(extracted.exists(), "expected extracted file to exist");
        let contents = fs::read_to_string(extracted).unwrap();
        assert_eq!(contents, "hello from unpack test");
    }
}
