#![cfg(loom)]

//! Loom model of the Async-mode WAL wake-up on a full stripe.
//!
//! Run with: `RUSTFLAGS="--cfg loom" cargo test --release --test havoc_loom_wal_async_wake`
//!
//! In `DurabilityMode::Async` only the background flusher drains a stripe,
//! and it sleeps on `FlushNotifier::wait_timeout` for the flush interval
//! between cycles. A writer appends while it holds the `current_timestamp`
//! commit lock. When its stripe is full, the writer calls the drain waker
//! (`FlushNotifier::notify`) before each nap.
//!
//! The model gives the flusher NO timer: it waits on the condvar without a
//! timeout, so only a wake-up can drain the ring. It checks, over every
//! interleaving of a writer that places more entries than the ring holds and
//! a flusher that drains and sleeps:
//!
//! - **progress without the timer**: the writer places every entry and both
//!   threads finish (loom reports a deadlock if a wake-up is lost: the writer
//!   would spin on a full ring while the flusher sleeps forever);
//! - **no lock-order edge**: the waker takes only the notifier's own mutex,
//!   never a lock the flusher holds while it drains, so a writer that holds
//!   the commit lock can wake it;
//! - **no lost or duplicated entry**: the flusher drains each entry once, in
//!   order.
//!
//! The notifier below mirrors `FlushNotifier` in
//! `src/storage/wal/concurrent_system.rs`: `notify` sets a flag under the
//! lock and signals; `wait` returns at once if the flag is set, and clears it
//! after a wait.

use loom::sync::atomic::{AtomicBool, Ordering};
use loom::sync::{Arc, Condvar, Mutex};
use loom::thread;

/// Entries the writer places: more than the ring holds.
const ENTRIES: u64 = 3;
/// Ring capacity in entries.
const CAPACITY: usize = 1;

struct Notifier {
    flag: Mutex<bool>,
    condvar: Condvar,
}

impl Notifier {
    fn new() -> Self {
        Self {
            flag: Mutex::new(false),
            condvar: Condvar::new(),
        }
    }

    /// `FlushNotifier::notify`.
    fn notify(&self) {
        let mut flag = self.flag.lock().unwrap();
        *flag = true;
        self.condvar.notify_one();
    }

    /// `FlushNotifier::wait_timeout` with the timeout removed.
    fn wait(&self) {
        let mut flag = self.flag.lock().unwrap();
        if *flag {
            *flag = false;
            return;
        }
        flag = self.condvar.wait(flag).unwrap();
        *flag = false;
    }
}

struct Wal {
    /// The stripe ring: pending entries in append order.
    ring: Mutex<Vec<u64>>,
    /// The segment: entries the flusher drained, in drain order.
    segment: Mutex<Vec<u64>>,
    /// `current_timestamp`, held by the writer across its appends.
    commit_clock: Mutex<()>,
    notifier: Notifier,
    writer_done: AtomicBool,
}

#[test]
fn full_stripe_wake_drains_without_the_timer() {
    // Preemption bound 3 keeps the run under a second; the unbounded model
    // also passes (about 7 minutes). Without the `notify` before the nap,
    // loom fails this model: the writer spins on a full ring while the
    // flusher sleeps ("Model exceeded maximum number of branches").
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(3);
    builder.check(|| {
        let wal = Arc::new(Wal {
            ring: Mutex::new(Vec::new()),
            segment: Mutex::new(Vec::new()),
            commit_clock: Mutex::new(()),
            notifier: Notifier::new(),
            writer_done: AtomicBool::new(false),
        });

        let writer = {
            let wal = Arc::clone(&wal);
            thread::spawn(move || {
                let _clock = wal.commit_clock.lock().unwrap();
                for entry in 1..=ENTRIES {
                    loop {
                        {
                            let mut ring = wal.ring.lock().unwrap();
                            if ring.len() < CAPACITY {
                                ring.push(entry);
                                break;
                            }
                        }
                        // The ring is full: wake the drainer, then nap.
                        wal.notifier.notify();
                        thread::yield_now();
                    }
                }
                wal.writer_done.store(true, Ordering::SeqCst);
                wal.notifier.notify();
            })
        };

        let flusher = {
            let wal = Arc::clone(&wal);
            thread::spawn(move || {
                loop {
                    // A drain takes the ring and the segment, never the
                    // commit clock.
                    let drained: Vec<u64> = std::mem::take(&mut *wal.ring.lock().unwrap());
                    wal.segment.lock().unwrap().extend(drained);
                    if wal.writer_done.load(Ordering::SeqCst) && wal.ring.lock().unwrap().is_empty()
                    {
                        return;
                    }
                    wal.notifier.wait();
                }
            })
        };

        writer.join().unwrap();
        flusher.join().unwrap();
        let segment = wal.segment.lock().unwrap().clone();
        assert_eq!(segment, (1..=ENTRIES).collect::<Vec<u64>>());
    });
}
