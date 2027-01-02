//! Receiving the pack files sent to `PUT /api/load-pack-file` (#123).
//!
//! Packs are hundreds of MiB, so the request body is written to a temp file
//! chunk by chunk and never held in memory. The file is in the registry root,
//! i.e. on the data volume the pack is unpacked to, under a name that is
//! neither served nor taken for registry content. It is removed when its
//! [`NamedTempFile`] is dropped, also if the client disconnects and warp drops
//! the handler's future. Only a killed server leaves it behind, for
//! [`remove_stale_uploads`] to clean up on the next start.

use std::fs;
use std::io;
use std::path::Path;

use bytes::Buf;
use futures::Stream;
use futures::StreamExt as _;
use tempfile::NamedTempFile;
use thiserror::Error;
use tokio::io::AsyncWriteExt as _;
use tracing::info;
use tracing::warn;

use crate::file_lock::try_lock;

const UPLOAD_PREFIX: &str = ".pack-upload-";

#[derive(Debug, Error)]
pub(crate) enum UploadError<E> {
    #[error("failed to create a file for the upload")]
    Create(#[source] io::Error),
    #[error("failed to write the upload to disk")]
    Write(#[source] io::Error),
    #[error("failed to read the request body")]
    Read(#[source] E),
    #[error("the upload is larger than {0} bytes")]
    TooLarge(u64),
}

/// Stream `body` to a new temp file in `root`, reading at most `max_bytes`.
pub(crate) async fn receive<S, B, E>(
    body: &mut S,
    root: &Path,
    max_bytes: u64,
) -> Result<NamedTempFile, UploadError<E>>
where
    S: Stream<Item = Result<B, E>> + Unpin,
    B: Buf,
{
    let upload = tempfile::Builder::new()
        .prefix(UPLOAD_PREFIX)
        .tempfile_in(root);
    match upload {
        Ok(upload) => receive_into(upload, body, max_bytes).await,
        Err(err) => {
            discard(body, max_bytes).await;
            Err(UploadError::Create(err))
        }
    }
}

async fn receive_into<S, B, E>(
    upload: NamedTempFile,
    body: &mut S,
    max_bytes: u64,
) -> Result<NamedTempFile, UploadError<E>>
where
    S: Stream<Item = Result<B, E>> + Unpin,
    B: Buf,
{
    // Tells `remove_stale_uploads` of another server on the same root that
    // the file is in use. Best effort: not every file system has locks, and a
    // server starting right now may be faster. That upload then fails.
    let _ = try_lock(upload.as_file());
    match write_body(&upload, body, max_bytes).await {
        Ok(()) => Ok(upload),
        Err(err) => {
            // Free the disk space before waiting for the client.
            drop(upload);
            if matches!(err, UploadError::Write(_)) {
                discard(body, max_bytes).await;
            }
            Err(err)
        }
    }
}

async fn write_body<S, B, E>(
    upload: &NamedTempFile,
    body: &mut S,
    max_bytes: u64,
) -> Result<(), UploadError<E>>
where
    S: Stream<Item = Result<B, E>> + Unpin,
    B: Buf,
{
    let file = upload.as_file().try_clone().map_err(UploadError::Write)?;
    let mut file = tokio::fs::File::from_std(file);
    let mut received: u64 = 0;
    while let Some(chunk) = body.next().await {
        let mut chunk = chunk.map_err(UploadError::Read)?;
        received = received.saturating_add(chunk.remaining() as u64);
        if received > max_bytes {
            return Err(UploadError::TooLarge(max_bytes));
        }
        file.write_all_buf(&mut chunk)
            .await
            .map_err(UploadError::Write)?;
    }
    // Writes finish in the background; this waits for the last one and
    // reports its error.
    file.flush().await.map_err(UploadError::Write)
}

/// Read and drop the rest of a refused upload, up to `max_bytes`. If we
/// responded with data unread, the connection would be closed on a client that
/// is still sending, which may then never see the response.
pub(crate) async fn discard<S, B, E>(body: &mut S, max_bytes: u64)
where
    S: Stream<Item = Result<B, E>> + Unpin,
    B: Buf,
{
    let mut discarded: u64 = 0;
    while let Some(Ok(chunk)) = body.next().await {
        discarded = discarded.saturating_add(chunk.remaining() as u64);
        if discarded > max_bytes {
            break;
        }
    }
}

/// Remove the uploads that a killed server left in `root`. Those locked by
/// another running server are kept. Failures are only logged: a leftover
/// wastes disk space, but is no reason not to start.
pub(crate) fn remove_stale_uploads(root: &Path) {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) => {
            warn!(
                "failed to look for stale uploads in {}: {}",
                root.display(),
                err
            );
            return;
        }
    };
    for entry in entries.flatten() {
        let is_upload = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(UPLOAD_PREFIX))
            && entry.file_type().is_ok_and(|t| t.is_file());
        if !is_upload {
            continue;
        }
        let path = entry.path();
        // Opened for writing, as NFS only grants exclusive locks on such files.
        let in_use = fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .is_ok_and(|file| matches!(try_lock(&file), Ok(false)));
        if in_use {
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => info!("removed stale upload {}", path.display()),
            Err(err) => warn!("failed to remove stale upload {}: {}", path.display(), err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    use bytes::Bytes;
    use futures::stream;
    use tempfile::tempdir;

    fn chunks(count: usize) -> impl Stream<Item = Result<Bytes, io::Error>> + Unpin {
        stream::iter((0..count).map(|_| Ok(Bytes::from_static(&[7; 100]))))
    }

    fn is_empty(dir: &Path) -> bool {
        fs::read_dir(dir).unwrap().next().is_none()
    }

    /// The limit counts the bytes received; no `Content-Length` is involved.
    #[tokio::test]
    async fn limit_applies_to_received_bytes() {
        let root = tempdir().unwrap();

        let upload = receive(&mut chunks(10), root.path(), 1000).await.unwrap();
        assert_eq!(upload.path().parent(), Some(root.path()));
        assert_eq!(fs::read(upload.path()).unwrap(), [7; 1000]);
        drop(upload);
        assert!(is_empty(root.path()));

        let mut body = chunks(20);
        let err = receive(&mut body, root.path(), 1000).await.unwrap_err();
        assert!(matches!(err, UploadError::TooLarge(1000)), "{err:?}");
        assert!(is_empty(root.path()));
        assert_eq!(body.count().await, 9, "must stop at the first excess chunk");
    }

    /// A chunk that counts itself as long as it is alive.
    struct Tracked(Bytes, Arc<AtomicUsize>);

    impl Buf for Tracked {
        fn remaining(&self) -> usize {
            self.0.remaining()
        }
        fn chunk(&self) -> &[u8] {
            self.0.chunk()
        }
        fn advance(&mut self, cnt: usize) {
            self.0.advance(cnt)
        }
    }

    impl Drop for Tracked {
        fn drop(&mut self) {
            self.1.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Each chunk is dropped before the next one is asked for, so the body
    /// never accumulates in memory.
    #[tokio::test]
    async fn body_is_consumed_incrementally() {
        let root = tempdir().unwrap();
        let alive = Arc::new(AtomicUsize::new(0));
        let mut body = stream::iter(0..50).map(|n| {
            assert_eq!(alive.fetch_add(1, Ordering::SeqCst), 0, "before chunk {n}");
            Ok::<_, io::Error>(Tracked(Bytes::from(vec![n; 1000]), alive.clone()))
        });
        let upload = receive(&mut body, root.path(), u64::MAX).await.unwrap();
        let expected: Vec<u8> = (0..50).flat_map(|n| [n; 1000]).collect();
        assert_eq!(fs::read(upload.path()).unwrap(), expected);
    }

    #[tokio::test]
    async fn upload_is_removed_if_the_body_fails() {
        let root = tempdir().unwrap();
        let failure = stream::iter([Err(io::Error::other("connection lost"))]);
        let mut body = chunks(3).chain(failure);
        let err = receive(&mut body, root.path(), 1000).await.unwrap_err();
        assert!(matches!(err, UploadError::Read(_)), "{err:?}");
        assert!(is_empty(root.path()));
    }

    /// Also for a body so small that only the final flush can fail. The rest
    /// of the body is read, so that the client gets to see the response.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn upload_is_removed_if_the_disk_is_full() {
        for count in [1, 100] {
            let root = tempdir().unwrap();
            let path = NamedTempFile::new_in(root.path()).unwrap().into_temp_path();
            let full = fs::OpenOptions::new()
                .write(true)
                .open("/dev/full")
                .unwrap();
            let upload = NamedTempFile::from_parts(full, path);
            let mut body = chunks(count);
            let err = receive_into(upload, &mut body, u64::MAX).await.unwrap_err();
            assert!(matches!(err, UploadError::Write(_)), "{err:?}");
            assert!(is_empty(root.path()));
            assert_eq!(body.count().await, 0);
        }
    }

    #[tokio::test]
    async fn stale_uploads_are_removed() {
        let root = tempdir().unwrap();
        let root = root.path();
        let stale = root.join(format!("{UPLOAD_PREFIX}stale"));
        fs::write(&stale, "x").unwrap();
        let others = [root.join("token.txt"), root.join(".unpack.lock")];
        for path in &others {
            fs::write(path, "x").unwrap();
        }
        let dir = root.join(format!("{UPLOAD_PREFIX}dir"));
        fs::create_dir(&dir).unwrap();
        let in_use = receive(&mut chunks(1), root, 1000).await.unwrap();

        remove_stale_uploads(root);

        assert!(!stale.exists());
        assert!(others.iter().all(|path| path.exists()));
        assert!(dir.exists());
        assert!(in_use.path().exists(), "an upload in progress must be kept");
    }
}
