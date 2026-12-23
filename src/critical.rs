//! Tracking of work that must not be cut short by a shutdown (#69).
//!
//! Publish, yank and pack-file merges run their write + commit (or
//! rollback) section on a detached task so a client disconnect can't cancel
//! it half-way. Those tasks outlive the HTTP connection, so the graceful
//! shutdown in `serve` can't see them through the connections alone; they
//! are spawned through this process-wide tracker instead, and
//! [`drain`] waits for them before the server returns.
//!
//! The tracker is process-wide, which fits the binary (one server per
//! process). With several servers in one process (tests), a draining
//! server also waits for the others' index updates, bounded by its
//! shutdown timeout.

use std::future::Future;
use std::sync::OnceLock;

use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::task::TaskTracker;

fn tracker() -> &'static TaskTracker {
    static TRACKER: OnceLock<TaskTracker> = OnceLock::new();
    TRACKER.get_or_init(TaskTracker::new)
}

/// Spawn a task that a graceful shutdown waits for (see [`drain`]).
pub(crate) fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tracker().spawn(future)
}

/// The number of tracked tasks still running.
pub(crate) fn running() -> usize {
    tracker().len()
}

/// Wait until no tracked task is running, or until `deadline`. Returns
/// whether all of them finished.
pub(crate) async fn drain(deadline: Instant) -> bool {
    let tracker = tracker();
    tracker.close();
    let finished = tokio::time::timeout_at(deadline, tracker.wait())
        .await
        .is_ok();
    // The tracker is process-wide; keep it usable for later servers (e.g.
    // several in one test process).
    tracker.reopen();
    finished
}
