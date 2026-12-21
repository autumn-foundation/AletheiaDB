//! PROSPECT APPARATUS (non-production, never merges).
//!
//! A persistent, lazily grown worker pool for `race_deadline` (arm P of the
//! 2026-12-21 assay). A worker takes jobs from one shared channel. `submit`
//! spawns a new worker only when no worker is idle, so the pool grows to the
//! peak number of jobs in flight, which `try_acquire_in_flight` already bounds
//! by `max_in_flight_queries`. A panicking job is caught; its captured result
//! sender drops while unwinding, so the caller still sees `WorkerDied`.
//!
//! Stubs: process-global (not per server); idle workers never exit; a job can
//! be picked by any idle worker (reservation counts, not identity).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// A unit of work for the pool.
pub type Job = Box<dyn FnOnce() + Send + 'static>;

static ENABLED: AtomicBool = AtomicBool::new(false);

struct Pool {
    tx: crossbeam_channel::Sender<Job>,
    rx: crossbeam_channel::Receiver<Job>,
    idle: AtomicUsize,
    threads: AtomicUsize,
}

fn pool() -> &'static Pool {
    static POOL: OnceLock<Pool> = OnceLock::new();
    POOL.get_or_init(|| {
        let (tx, rx) = crossbeam_channel::unbounded();
        Pool {
            tx,
            rx,
            idle: AtomicUsize::new(0),
            threads: AtomicUsize::new(0),
        }
    })
}

/// Turn arm P on or off for the whole process.
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::SeqCst);
}

/// Whether arm P is on.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Number of pool threads started so far.
pub fn threads() -> usize {
    pool().threads.load(Ordering::SeqCst)
}

/// Run `job` on a pool worker, starting one if none is idle.
pub fn submit(job: Job) {
    let p = pool();
    // Reserve an idle worker for this job, or start a new one for it.
    let reserved = p
        .idle
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
        .is_ok();
    if !reserved {
        p.threads.fetch_add(1, Ordering::SeqCst);
        let rx = p.rx.clone();
        std::thread::spawn(move || worker(&rx));
    }
    // The pool owns `rx` for the process lifetime, so the send cannot fail.
    let _ = p.tx.send(job);
}

fn worker(rx: &crossbeam_channel::Receiver<Job>) {
    let p = pool();
    // Each job was reserved by `submit` (an idle slot taken, or this worker
    // started for it); the worker gives its slot back after the job.
    while let Ok(job) = rx.recv() {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
        p.idle.fetch_add(1, Ordering::SeqCst);
    }
}
