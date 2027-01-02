//! Cross-process advisory locks on the registry's files (#72).
//!
//! The in-process locks (`Index::lock_publish`, the unpack mutex in
//! `pack.rs`) only serialize writers inside one process. An `unpack` CLI run
//! against the root of a live `serve` is a separate process, so the index and
//! toolchain writes are also guarded by `flock(2)` locks on files in the
//! registry. They are always taken *after* the matching in-process lock, so
//! within one process at most one task waits on each lock file.
//!
//! The lock is tied to the open file: it is released when the [`FileLock`]
//! is dropped, and by the kernel if the process dies, so a crashed writer
//! can't leave a stale lock behind. The lock files themselves are empty and
//! are never removed (removing them would let two processes lock different
//! inodes under the same name).

use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::os::unix::io::AsRawFd as _;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Context as _;
use anyhow::Result;
use tracing::warn;

/// Upper bound of the delay between two attempts to take a contended lock.
const MAX_RETRY_DELAY: Duration = Duration::from_millis(100);

/// Whether the "file locking is not supported" warning was logged already
/// (it would otherwise repeat on every publish).
static UNSUPPORTED_WARNED: AtomicBool = AtomicBool::new(false);

/// An exclusive `flock(2)` lock, held until this value is dropped.
#[derive(Debug)]
pub(crate) struct FileLock {
    /// `None` if the filesystem doesn't support `flock` (see [`lock`]).
    _file: Option<File>,
}

/// Take an exclusive lock on `path`, creating the file if needed.
///
/// If another process holds the lock, this waits for it (logging once that
/// it does), retrying without blocking a runtime thread. `what` names the
/// protected resource in that message.
///
/// Polling is not fair: a process taking the lock back-to-back (a server
/// under a stream of publishes) can make a waiter retry for a while. That
/// is accepted for the rare admin `unpack` run, in exchange for waits that
/// can be cancelled (dropped) and don't tie up a blocking-pool thread.
///
/// On filesystems without `flock` support (`ENOLCK`, `EOPNOTSUPP`), the lock
/// is skipped with a warning, leaving only the in-process serialization, as
/// before #72.
pub(crate) async fn lock(path: &Path, what: &str) -> Result<FileLock> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("failed to open lock file {}", path.display()))?;

    let mut delay = Duration::from_millis(5);
    let mut waiting = false;
    loop {
        match try_lock(&file) {
            Ok(true) => {
                if waiting {
                    warn!("acquired lock {}", path.display());
                }
                return Ok(FileLock { _file: Some(file) });
            }
            Ok(false) => {
                if !waiting {
                    warn!(
                        "{} is locked by another process (is a crates-registry server or \
                         unpack running on this registry?); waiting for it to release {}",
                        what,
                        path.display()
                    );
                    waiting = true;
                }
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(MAX_RETRY_DELAY);
            }
            Err(err) if unsupported(&err) => {
                if !UNSUPPORTED_WARNED.swap(true, Ordering::Relaxed) {
                    warn!(
                        "file locking is not supported for {} ({}); registry writes are only \
                     serialized within this process",
                        path.display(),
                        err
                    );
                }
                return Ok(FileLock { _file: None });
            }
            Err(err) => {
                return Err(err).with_context(|| format!("failed to lock {}", path.display()))
            }
        }
    }
}

/// Try to take an exclusive lock on `file` without blocking. `Ok(false)`
/// means another open file description holds it.
pub(crate) fn try_lock(file: &File) -> io::Result<bool> {
    loop {
        // SAFETY: `flock` only takes a file descriptor, which `file` keeps
        // open for the duration of the call.
        let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if ret == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(code) if code == libc::EWOULDBLOCK => return Ok(false),
            _ => return Err(err),
        }
    }
}

fn unsupported(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::ENOLCK) | Some(libc::EOPNOTSUPP)
    )
}

#[cfg(test)]
pub(crate) mod test_support {
    //! Holding a lock from a *second process*, for tests that check the
    //! cross-process serialization. The test binary re-runs itself with
    //! only [`hold_lock_in_child_process`] selected.

    use std::io::BufRead as _;
    use std::io::BufReader;
    use std::path::Path;
    use std::process::Child;
    use std::process::Command;
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::time::Duration;

    const ENV: &str = "CRATES_REGISTRY_TEST_HOLD_LOCK";
    const READY: &str = "LOCK-HELD";
    const READY_TIMEOUT: Duration = Duration::from_secs(30);

    /// A child process holding a lock; dropping it kills the child, which
    /// releases the lock.
    pub(crate) struct LockHolder(Child);

    impl LockHolder {
        /// Release the lock by terminating the holder process.
        pub(crate) fn release(mut self) {
            self.kill();
        }

        fn kill(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    impl Drop for LockHolder {
        fn drop(&mut self) {
            self.kill();
        }
    }

    /// Spawn a separate process that takes the lock on `path` and holds it
    /// until killed. Returns once the child reports the lock is held.
    pub(crate) fn hold_lock_in_child_process(path: &Path) -> LockHolder {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "file_lock::test_support::lock_holder_process",
                "--include-ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(ENV, path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("failed to spawn lock holder process");
        let stdout = child.stdout.take().unwrap();
        let holder = LockHolder(child);
        // libtest prints `test <name> ... ` without a newline before the
        // test body runs, so the marker can share a line with it. Read on a
        // thread so a child that never gets the lock fails the test
        // instead of hanging it.
        let (ready_tx, ready_rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(line) if line.trim_end().ends_with(READY) => {
                        let _ = ready_tx.send(Ok(()));
                        return;
                    }
                    Ok(_) => continue,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err.to_string()));
                        return;
                    }
                }
            }
            let _ = ready_tx.send(Err("exited before taking the lock".to_string()));
        });
        match ready_rx.recv_timeout(READY_TIMEOUT) {
            Ok(Ok(())) => holder,
            Ok(Err(err)) => panic!("lock holder process failed: {err}"),
            Err(_) => panic!("lock holder process did not take the lock in {READY_TIMEOUT:?}"),
        }
    }

    /// Not a real test: the body of the child process spawned by
    /// [`hold_lock_in_child_process`]. Takes the lock, reports it, then
    /// holds it until stdin is closed or the process is killed.
    #[test]
    #[ignore = "helper process for cross-process lock tests"]
    fn lock_holder_process() {
        let Some(path) = std::env::var_os(ENV) else {
            return;
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _lock = runtime
            .block_on(super::lock(Path::new(&path), "test"))
            .unwrap();
        println!("\n{READY}");
        let mut sink = String::new();
        // Returns when the parent closes stdin (or dies).
        let _ = std::io::stdin().read_line(&mut sink);
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::hold_lock_in_child_process;
    use super::*;

    use std::time::Duration;

    use tempfile::TempDir;
    use tokio::time::timeout;

    #[tokio::test]
    async fn lock_is_reentrant_after_release() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("x.lock");
        drop(lock(&path, "test").await.unwrap());
        drop(lock(&path, "test").await.unwrap());
        assert!(path.is_file());
    }

    #[tokio::test]
    async fn second_open_file_waits_for_the_first() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("x.lock");
        let first = lock(&path, "test").await.unwrap();
        assert!(
            timeout(Duration::from_millis(300), lock(&path, "test"))
                .await
                .is_err(),
            "lock taken twice"
        );
        drop(first);
        timeout(Duration::from_secs(10), lock(&path, "test"))
            .await
            .expect("lock not taken after release")
            .unwrap();
    }

    #[tokio::test]
    async fn lock_held_by_another_process_blocks_until_it_exits() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("x.lock");
        let holder = hold_lock_in_child_process(&path);
        assert!(
            timeout(Duration::from_millis(500), lock(&path, "test"))
                .await
                .is_err(),
            "lock held by another process was taken"
        );
        holder.release();
        timeout(Duration::from_secs(10), lock(&path, "test"))
            .await
            .expect("lock not taken after the other process exited")
            .unwrap();
    }
}
