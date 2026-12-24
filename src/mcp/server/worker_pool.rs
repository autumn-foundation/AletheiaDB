//! Worker threads for timed MCP reads (Issue #4104, ADR-0079).
//!
//! A timed read runs on a worker while the caller waits with a deadline. A
//! worker that finishes a read parks and takes the next one, so a steady load
//! starts no threads.
//!
//! - **One pool per server.** Clones of a server share it. The threads end when
//!   the last clone drops.
//! - **Bounded by the in-flight cap.** A read holds an [`InFlightGuard`] from
//!   before [`WorkerPool::submit`] until its worker has parked. A thread starts
//!   only when none is parked, so a cap of `n` allows at most `n` live workers.
//! - **Idle threads end** after the pool's keep-alive.
//! - **A panic ends its thread.** The unwind frees the slot and drops the reply
//!   sender, and the next read starts a fresh thread.

use std::sync::mpsc::{self, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Weak};
use std::thread::ThreadId;
use std::time::Duration;

use parking_lot::Mutex;
use rmcp::model::CallToolResult;

use super::InFlightGuard;

/// How long a worker waits for its next read before it ends.
const KEEP_ALIVE: Duration = Duration::from_secs(10);

/// One read for a worker to run.
///
/// Fields drop in this order when the job is dropped without running, so the
/// slot is free before the caller sees the closed channel.
pub(super) struct Job {
    pub(super) slot: InFlightGuard,
    pub(super) run: Box<dyn FnOnce() -> CallToolResult + Send>,
    pub(super) reply: Sender<CallToolResult>,
}

/// A worker that waits for a job. `job_tx` carries one job at most.
struct ParkedWorker {
    thread: ThreadId,
    job_tx: SyncSender<Job>,
}

/// The parked workers, most recently used last.
///
/// Workers hold this through a [`Weak`]. When the pool drops, the senders drop
/// with it, and each parked worker sees a closed channel and ends.
struct Parking {
    workers: Mutex<Vec<ParkedWorker>>,
}

/// Reusable worker threads for one MCP server.
pub(super) struct WorkerPool {
    parking: Arc<Parking>,
    keep_alive: Duration,
}

impl WorkerPool {
    pub(super) fn new() -> Self {
        Self::with_keep_alive(KEEP_ALIVE)
    }

    fn with_keep_alive(keep_alive: Duration) -> Self {
        Self {
            parking: Arc::new(Parking {
                workers: Mutex::new(Vec::new()),
            }),
            keep_alive,
        }
    }

    /// Run `job` on a parked worker, or on a new thread when none is parked.
    ///
    /// If the OS refuses a new thread, the job is dropped. Its caller then sees
    /// a closed reply channel, the same as for a worker that panicked.
    pub(super) fn submit(&self, job: Job) {
        // Take the most recently parked worker: its caches are warm, and the
        // surplus workers of a past burst reach their keep-alive.
        let parked = self.parking.workers.lock().pop();
        let job = match parked {
            Some(worker) => match worker.job_tx.send(job) {
                Ok(()) => return,
                Err(mpsc::SendError(job)) => job,
            },
            None => job,
        };

        let parking = Arc::downgrade(&self.parking);
        let keep_alive = self.keep_alive;
        let spawned = std::thread::Builder::new()
            .name("aletheia-mcp-read".to_string())
            .spawn(move || work(&parking, keep_alive, job));
        if let Err(e) = spawned {
            eprintln!("aletheia-mcp: cannot start a worker thread for a timed read: {e}");
        }
    }
}

/// Body of a worker thread: run `job`, then each job sent while parked.
fn work(parking: &Weak<Parking>, keep_alive: Duration, mut job: Job) {
    loop {
        // `slot` is bound last, so an unwind out of `run` frees it before the
        // reply sender drops.
        let Job { reply, run, slot } = job;
        let result = run();
        // Park, then free the slot, then reply. A caller that holds a slot or
        // the reply can then rely on this worker being available.
        let job_rx = parking.upgrade().map(|p| p.park());
        drop(slot);
        // An error means that the caller timed out; the result is discarded.
        let _ = reply.send(result);

        match job_rx.and_then(|rx| next_job(parking, keep_alive, &rx)) {
            Some(next) => job = next,
            None => return,
        }
    }
}

/// Wait for the parked worker's next job. `None` means that the thread ends:
/// it was idle for `keep_alive`, or the pool is gone.
fn next_job(
    parking: &Weak<Parking>,
    keep_alive: Duration,
    job_rx: &mpsc::Receiver<Job>,
) -> Option<Job> {
    match job_rx.recv_timeout(keep_alive) {
        Ok(job) => Some(job),
        Err(RecvTimeoutError::Disconnected) => None,
        Err(RecvTimeoutError::Timeout) => {
            if parking.upgrade().is_some_and(|p| p.unpark_current()) {
                return None;
            }
            // `submit` took this worker as it timed out, so a job is on its
            // way. If the pool dropped instead, this returns an error at once.
            job_rx.recv().ok()
        }
    }
}

impl Parking {
    /// Offer the current thread to `submit`.
    fn park(&self) -> mpsc::Receiver<Job> {
        let (job_tx, job_rx) = mpsc::sync_channel(1);
        self.workers.lock().push(ParkedWorker {
            thread: std::thread::current().id(),
            job_tx,
        });
        job_rx
    }

    /// Withdraw the current thread. `false` if `submit` already took it.
    fn unpark_current(&self) -> bool {
        let me = std::thread::current().id();
        let mut workers = self.workers.lock();
        match workers.iter().position(|w| w.thread == me) {
            Some(i) => {
                workers.remove(i);
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests;
