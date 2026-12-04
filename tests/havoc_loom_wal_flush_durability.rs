#![cfg(loom)]

//! Loom model of the WAL flush durability contract.
//!
//! Run with: `RUSTFLAGS="--cfg loom" cargo test --release --test havoc_loom_wal_flush_durability`
//!
//! `ConcurrentWalSystem::flush()` promises that every entry appended before
//! the call is on disk when it returns `Ok`. Two threads drain the ring
//! buffer: the background flusher and the foreground `flush()`. A drained
//! entry is in neither the ring nor the segment until its drainer writes it.
//!
//! The invariant that keeps the contract:
//!
//! > **Every drainer takes the segment `writer` lock before it drains, and
//! > holds it until the drained entries are written.**
//!
//! Then "drained but not yet written" can only exist while `writer` is held.
//! `flush()` takes `writer` before it looks at the ring, so when it gets the
//! lock, every earlier drain has been written, and it drains and writes the
//! rest itself.
//!
//! The model checks all interleavings of:
//!
//! - a background cycle (`writer` → `commit_membership` → drain → write),
//! - a foreground `flush()` (the same order), and
//! - a committer that takes only `commit_membership` (the append→register
//!   window of `append_batch_and_commit`),
//!
//! and asserts both the contract and freedom from deadlock under the lock order
//! `writer` → `commit_membership`.
//!
//! A second model keeps the old background cycle (drain under
//! `commit_membership` only, then take `writer` to write) and shows that loom
//! finds the interleaving where `flush()` returns before the entry is written.

use loom::sync::{Arc, Mutex};
use loom::thread;

/// The appended entry the contract is about.
const ENTRY: u64 = 1;

struct WalModel {
    /// The segment writer lock. The data it guards is the segment on disk.
    writer: Mutex<Vec<u64>>,
    /// The membership lock for append→register and drain→epoch-open.
    commit_membership: Mutex<()>,
    /// The striped ring buffer, reduced to one queue.
    ring: Mutex<Vec<u64>>,
}

impl WalModel {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            writer: Mutex::new(Vec::new()),
            commit_membership: Mutex::new(()),
            ring: Mutex::new(Vec::new()),
        })
    }

    fn append(&self, entry: u64) {
        self.ring.lock().unwrap().push(entry);
    }

    /// Drain the ring under the membership lock, as `drain_and_open_epoch`
    /// and `drain_ring_and_open_epoch` do.
    fn drain_under_membership(&self) -> Vec<u64> {
        let _membership = self.commit_membership.lock().unwrap();
        std::mem::take(&mut *self.ring.lock().unwrap())
    }

    /// The fixed background cycle and the foreground `flush()`: take
    /// `writer`, drain, write, release.
    fn drain_and_write_under_writer(&self) {
        let mut segment = self.writer.lock().unwrap();
        let drained = self.drain_under_membership();
        segment.extend(drained);
    }

    /// The old background cycle: drain, release, then take `writer` to write.
    fn racy_background_cycle(&self) {
        let drained = self.drain_under_membership();
        // A drained entry is in neither the ring nor the segment here.
        thread::yield_now();
        self.writer.lock().unwrap().extend(drained);
    }

    /// The append→register window of `append_batch_and_commit`.
    fn commit(&self, entry: u64) {
        let _membership = self.commit_membership.lock().unwrap();
        self.ring.lock().unwrap().push(entry);
    }

    fn on_disk(&self, entry: u64) -> bool {
        self.writer.lock().unwrap().contains(&entry)
    }
}

/// The fixed protocol: `flush()` returns only after an earlier append is on
/// disk, whichever thread drained it.
#[test]
fn flush_after_append_is_durable_when_every_drainer_holds_writer() {
    loom::model(|| {
        let wal = WalModel::new();
        wal.append(ENTRY);

        let background = {
            let wal = Arc::clone(&wal);
            thread::spawn(move || wal.drain_and_write_under_writer())
        };

        // Foreground flush().
        wal.drain_and_write_under_writer();
        assert!(
            wal.on_disk(ENTRY),
            "flush() returned before an earlier append was on disk"
        );

        background.join().unwrap();
        let segment = wal.writer.lock().unwrap();
        assert_eq!(segment.as_slice(), &[ENTRY], "the entry is written once");
    });
}

/// The fixed protocol does not deadlock with a committer in its
/// append→register window: `writer` → `commit_membership` is the only nested
/// order, and the committer takes `commit_membership` alone.
#[test]
fn fixed_protocol_does_not_deadlock_with_a_committer() {
    loom::model(|| {
        let wal = WalModel::new();

        let background = {
            let wal = Arc::clone(&wal);
            thread::spawn(move || wal.drain_and_write_under_writer())
        };
        let committer = {
            let wal = Arc::clone(&wal);
            thread::spawn(move || wal.commit(ENTRY))
        };

        committer.join().unwrap();
        // The commit is now in the ring or on disk. flush() makes it durable.
        wal.drain_and_write_under_writer();
        assert!(
            wal.on_disk(ENTRY),
            "flush() after a commit left it off disk"
        );
        background.join().unwrap();
    });
}

/// The old protocol breaks the contract: loom finds the interleaving where
/// the background cycle has drained the entry, `flush()` finds the ring
/// empty and returns, and the entry is not on disk yet.
#[test]
#[should_panic(expected = "flush() returned before an earlier append was on disk")]
fn old_background_cycle_lets_flush_return_before_the_write() {
    loom::model(|| {
        let wal = WalModel::new();
        wal.append(ENTRY);

        let background = {
            let wal = Arc::clone(&wal);
            thread::spawn(move || wal.racy_background_cycle())
        };

        wal.drain_and_write_under_writer();
        assert!(
            wal.on_disk(ENTRY),
            "flush() returned before an earlier append was on disk"
        );

        background.join().unwrap();
    });
}
