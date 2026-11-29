//! Bounded, diagnosable segment writer lock for the WAL (Issue #3804).
//!
//! The flush coordinator holds this lock during all segment I/O, fsync
//! included. On a hung volume an fsync can stay blocked forever.
//!
//! - Foreground callers use [`WriterLock::lock_bounded`]. They wait at most
//!   the budget, then get an error that names the holder site, the holder
//!   phase, and the time in that phase.
//! - The background flusher uses [`WriterLock::lock`], with no bound. Its
//!   heartbeat (Issue #3798) reports a stall.
//!
//! The bound is deadlock detection, not a latency SLA.
//!
//! # Invariants
//!
//! - I1: While a [`WriterGuard`] exists, `phase != Idle` and `holder` is the
//!   token of the thread that holds it.
//! - I2: After the guard drops, `phase == Idle` and `holder == 0`.
//! - I3: Only the holder writes the holder fields. Other threads read them
//!   without the lock, so a report can be out of date.
//! - I4: A thread that holds the lock cannot take it again. It gets an
//!   error, not a self-deadlock.
//!
//! This module runs on the flush thread. It must not panic and must not use
//! the print macros.

use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::{Mutex, MutexGuard};

use super::group_commit::current_thread_token;
use super::monotonic_micros;

/// What the holder of the writer lock does now.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WriterPhase {
    /// Nobody holds the lock.
    Idle = 0,
    /// The lock is held. No file I/O has started.
    Locked = 1,
    /// Opens a segment file.
    Open = 2,
    /// Writes entries to the segment.
    Write = 3,
    /// Runs `fsync` on the segment.
    Fsync = 4,
    /// Seals the segment: metadata, fsync, old-segment cleanup.
    Rotate = 5,
}

impl WriterPhase {
    /// Decode a stored phase. An unknown value reads as `Idle`.
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Locked,
            2 => Self::Open,
            3 => Self::Write,
            4 => Self::Fsync,
            5 => Self::Rotate,
            _ => Self::Idle,
        }
    }

    /// Stable name for diagnostics.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Locked => "locked",
            Self::Open => "open",
            Self::Write => "write",
            Self::Fsync => "fsync",
            Self::Rotate => "rotate",
        }
    }
}

/// Which caller takes the writer lock.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WriterSite {
    /// The background flush thread.
    BackgroundFlush = 1,
    /// `ConcurrentWalSystem::flush`.
    Flush = 2,
    /// `ConcurrentWalSystem::append_sync`.
    AppendSync = 3,
    /// Synchronous `ConcurrentWalSystem::append_batch`.
    AppendBatch = 4,
    /// Synchronous `ConcurrentWalSystem::commit`.
    Commit = 5,
    /// WAL key rotation: flush, seal, advance, reopen.
    KeyRotation = 6,
}

impl WriterSite {
    /// Name of a stored site. `0` means no holder.
    fn name_of(value: u8) -> &'static str {
        match value {
            1 => Self::BackgroundFlush.as_str(),
            2 => Self::Flush.as_str(),
            3 => Self::AppendSync.as_str(),
            4 => Self::AppendBatch.as_str(),
            5 => Self::Commit.as_str(),
            6 => Self::KeyRotation.as_str(),
            _ => "none",
        }
    }

    /// Stable name for diagnostics.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::BackgroundFlush => "background_flush",
            Self::Flush => "flush",
            Self::AppendSync => "append_sync",
            Self::AppendBatch => "append_batch",
            Self::Commit => "commit",
            Self::KeyRotation => "key_rotation",
        }
    }
}

/// Why an acquisition failed. The text is the forensic report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WriterLockError(pub(crate) String);

impl std::fmt::Display for WriterLockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Mutex with holder tracking and a bounded acquisition.
pub(crate) struct WriterLock<T> {
    inner: Mutex<T>,
    /// [`WriterPhase`] of the holder.
    phase: AtomicU8,
    /// [`monotonic_micros`] when the holder started its phase.
    phase_since: AtomicU64,
    /// Thread token of the holder. `0` when idle.
    holder: AtomicU64,
    /// [`WriterSite`] of the holder. `0` when idle.
    holder_site: AtomicU8,
    /// Bounded acquisitions that timed out.
    acquire_timeouts: AtomicU64,
}

impl<T> WriterLock<T> {
    /// Make a new lock around `value`.
    pub(crate) fn new(value: T) -> Self {
        Self {
            inner: Mutex::new(value),
            phase: AtomicU8::new(WriterPhase::Idle as u8),
            phase_since: AtomicU64::new(0),
            holder: AtomicU64::new(0),
            holder_site: AtomicU8::new(0),
            acquire_timeouts: AtomicU64::new(0),
        }
    }

    /// Take the lock with no time limit.
    ///
    /// # Errors
    ///
    /// Fails only for a re-entrant acquisition (I4).
    pub(crate) fn lock(&self, site: WriterSite) -> Result<WriterGuard<'_, T>, WriterLockError> {
        let me = self.refuse_reentry(site)?;
        Ok(self.claim(self.inner.lock(), site, me))
    }

    /// Take the lock, waiting at most `budget_ms`.
    ///
    /// `0` means no bound. A budget too large for an `Instant` also means no
    /// bound, so a bad value cannot panic.
    ///
    /// # Errors
    ///
    /// Fails for a re-entrant acquisition (I4), or when the wait exceeds
    /// `budget_ms`. The timeout error names the holder and its phase.
    pub(crate) fn lock_bounded(
        &self,
        site: WriterSite,
        budget_ms: u64,
    ) -> Result<WriterGuard<'_, T>, WriterLockError> {
        let me = self.refuse_reentry(site)?;
        // Fast path: no deadline when the lock is free.
        if let Some(guard) = self.inner.try_lock() {
            return Ok(self.claim(guard, site, me));
        }
        let start = Instant::now();
        let budget = Duration::from_millis(budget_ms);
        if budget_ms == 0 || start.checked_add(budget).is_none() {
            return Ok(self.claim(self.inner.lock(), site, me));
        }
        match self.inner.try_lock_until(start + budget) {
            Some(guard) => Ok(self.claim(guard, site, me)),
            None => {
                self.acquire_timeouts.fetch_add(1, Ordering::Relaxed);
                Err(self.timeout_error(site, start.elapsed(), budget_ms))
            }
        }
    }

    /// The phase of the current holder.
    pub(crate) fn phase(&self) -> WriterPhase {
        WriterPhase::from_u8(self.phase.load(Ordering::Acquire))
    }

    /// Thread token of the current holder (`0` when idle).
    #[cfg(test)]
    pub(crate) fn holder(&self) -> u64 {
        self.holder.load(Ordering::Acquire)
    }

    /// Bounded acquisitions that timed out.
    pub(crate) fn acquire_timeouts(&self) -> u64 {
        self.acquire_timeouts.load(Ordering::Relaxed)
    }

    /// Return this thread's token, or refuse if this thread is the holder.
    fn refuse_reentry(&self, site: WriterSite) -> Result<u64, WriterLockError> {
        let me = current_thread_token();
        if self.holder.load(Ordering::Acquire) == me {
            return Err(WriterLockError(format!(
                "refused a re-entrant acquisition of the WAL segment writer lock at site '{}': \
                 this thread already holds it at site '{}'. Release the lock first.",
                site.as_str(),
                WriterSite::name_of(self.holder_site.load(Ordering::Acquire)),
            )));
        }
        Ok(me)
    }

    /// Record the new holder (I1) and wrap the guard.
    fn claim<'a>(
        &'a self,
        guard: MutexGuard<'a, T>,
        site: WriterSite,
        me: u64,
    ) -> WriterGuard<'a, T> {
        self.holder.store(me, Ordering::Release);
        self.holder_site.store(site as u8, Ordering::Release);
        let guard = WriterGuard { lock: self, guard };
        guard.set_phase(WriterPhase::Locked);
        guard
    }

    /// Build the forensic report for a timed-out acquisition.
    fn timeout_error(&self, site: WriterSite, waited: Duration, budget_ms: u64) -> WriterLockError {
        let phase = self.phase();
        let in_phase_ms = if phase == WriterPhase::Idle {
            0
        } else {
            monotonic_micros().saturating_sub(self.phase_since.load(Ordering::Acquire)) / 1_000
        };
        WriterLockError(format!(
            "timed out acquiring the WAL segment writer lock at site '{site}' after {waited} ms \
             (acquire_timeout_ms = {budget_ms}): possible hung disk or deadlock. Holder: site \
             '{holder_site}', thread token {holder}, phase '{phase}' for {in_phase_ms} ms.",
            site = site.as_str(),
            waited = waited.as_millis(),
            holder_site = WriterSite::name_of(self.holder_site.load(Ordering::Acquire)),
            holder = self.holder.load(Ordering::Acquire),
            phase = phase.as_str(),
        ))
    }
}

/// Proof that the caller holds the writer lock.
///
/// Drop resets the holder fields before it releases the mutex (I2).
pub(crate) struct WriterGuard<'a, T> {
    lock: &'a WriterLock<T>,
    guard: MutexGuard<'a, T>,
}

impl<T> WriterGuard<'_, T> {
    /// Record the phase the holder starts now.
    pub(crate) fn set_phase(&self, phase: WriterPhase) {
        self.lock
            .phase_since
            .store(monotonic_micros(), Ordering::Release);
        self.lock.phase.store(phase as u8, Ordering::Release);
    }
}

impl<T> Drop for WriterGuard<'_, T> {
    fn drop(&mut self) {
        // Runs before the `guard` field drops, so the mutex is still held.
        self.lock
            .phase
            .store(WriterPhase::Idle as u8, Ordering::Release);
        self.lock.holder_site.store(0, Ordering::Release);
        self.lock.holder.store(0, Ordering::Release);
    }
}

impl<T> Deref for WriterGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.guard
    }
}

impl<T> DerefMut for WriterGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.guard
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::sync::{Arc, mpsc};
    use std::time::{Duration, Instant};

    /// Upper limit for a call that must not hang. A failure means the bound
    /// does not work.
    const HANG: Duration = Duration::from_secs(10);

    /// Hold the lock on a helper thread in `phase` until `release` fires.
    fn hold_in_phase(
        lock: &Arc<WriterLock<u32>>,
        site: WriterSite,
        phase: WriterPhase,
    ) -> (mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let lock = Arc::clone(lock);
        let handle = std::thread::spawn(move || {
            let guard = lock.lock(site).expect("holder lock");
            guard.set_phase(phase);
            ready_tx.send(()).expect("ready");
            let _ = release_rx.recv();
            drop(guard);
        });
        ready_rx.recv_timeout(HANG).expect("holder ready");
        (release_tx, handle)
    }

    /// Run `f` on a thread. Fail if it does not finish within [`HANG`].
    fn finishes<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> R {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(HANG)
            .expect("call hung: the acquisition is not bounded")
    }

    #[test]
    fn uncontended_bounded_lock_succeeds() {
        let lock = WriterLock::new(7_u32);
        let mut guard = lock.lock_bounded(WriterSite::Flush, 50).expect("lock");
        *guard += 1;
        drop(guard);
        assert_eq!(*lock.lock(WriterSite::Flush).expect("lock"), 8);
        assert_eq!(lock.acquire_timeouts(), 0);
    }

    #[test]
    fn guard_records_phase_and_holder() {
        let lock = WriterLock::new(0_u32);
        let guard = lock.lock(WriterSite::Flush).expect("lock");
        assert_eq!(lock.phase(), WriterPhase::Locked);
        assert_ne!(lock.holder(), 0);
        guard.set_phase(WriterPhase::Fsync);
        assert_eq!(lock.phase(), WriterPhase::Fsync);
        drop(guard);
        assert_eq!(lock.phase(), WriterPhase::Idle);
        assert_eq!(lock.holder(), 0);
    }

    #[test]
    fn bounded_lock_times_out_behind_fsync_holder_and_names_phase() {
        let lock = Arc::new(WriterLock::new(0_u32));
        let (release, holder) =
            hold_in_phase(&lock, WriterSite::BackgroundFlush, WriterPhase::Fsync);

        let waiter = Arc::clone(&lock);
        let (result, waited) = finishes(move || {
            let start = Instant::now();
            let r = waiter.lock_bounded(WriterSite::Flush, 100).map(|_| ());
            (r, start.elapsed())
        });

        let err = result.expect_err("must time out behind a stuck holder");
        let text = err.to_string();
        for needle in [
            "'flush'",
            "'background_flush'",
            "'fsync'",
            "acquire_timeout_ms = 100",
        ] {
            assert!(text.contains(needle), "missing {needle:?} in: {text}");
        }
        assert!(
            waited >= Duration::from_millis(100),
            "returned early: {waited:?}"
        );
        assert_eq!(lock.acquire_timeouts(), 1);

        release.send(()).expect("release");
        holder.join().expect("holder");
        assert!(lock.lock_bounded(WriterSite::Flush, 100).is_ok());
    }

    #[test]
    fn zero_budget_waits_without_limit() {
        let lock = Arc::new(WriterLock::new(0_u32));
        let (release, holder) = hold_in_phase(&lock, WriterSite::AppendSync, WriterPhase::Write);
        let waiter = Arc::clone(&lock);
        let (tx, rx) = mpsc::channel();
        let join = std::thread::spawn(move || {
            let ok = waiter.lock_bounded(WriterSite::Flush, 0).is_ok();
            let _ = tx.send(ok);
        });
        // Still waiting well past any small bound.
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        release.send(()).expect("release");
        assert!(rx.recv_timeout(HANG).expect("waiter finishes"));
        holder.join().expect("holder");
        join.join().expect("waiter");
        assert_eq!(lock.acquire_timeouts(), 0);
    }

    #[test]
    fn huge_budget_does_not_panic() {
        let lock = WriterLock::new(0_u32);
        assert!(lock.lock_bounded(WriterSite::Flush, u64::MAX).is_ok());
        let lock = Arc::new(WriterLock::new(0_u32));
        let (release, holder) = hold_in_phase(&lock, WriterSite::Commit, WriterPhase::Rotate);
        let waiter = Arc::clone(&lock);
        let join =
            std::thread::spawn(move || waiter.lock_bounded(WriterSite::Flush, u64::MAX).is_ok());
        std::thread::sleep(Duration::from_millis(50));
        release.send(()).expect("release");
        assert!(join.join().expect("no panic"));
        holder.join().expect("holder");
    }

    #[test]
    fn reentrant_acquisition_is_refused() {
        let lock = Arc::new(WriterLock::new(0_u32));
        let inner = Arc::clone(&lock);
        let (bounded_refused, inner_err) = finishes(move || {
            let guard = inner.lock(WriterSite::KeyRotation).expect("outer");
            let bounded = inner.lock_bounded(WriterSite::Flush, 50).map(|_| ()).err();
            let unbounded = inner.lock(WriterSite::BackgroundFlush).map(|_| ()).err();
            drop(guard);
            (bounded.is_some(), unbounded)
        });
        assert!(bounded_refused, "bounded re-entry must fail");
        let text = inner_err.expect("unbounded re-entry must fail").to_string();
        assert!(text.contains("re-entrant"), "{text}");
        assert!(text.contains("'key_rotation'"), "{text}");
        // A refusal is not a timeout.
        assert_eq!(lock.acquire_timeouts(), 0);
    }

    #[test]
    fn timeout_names_every_phase() {
        for phase in [
            WriterPhase::Locked,
            WriterPhase::Open,
            WriterPhase::Write,
            WriterPhase::Fsync,
            WriterPhase::Rotate,
        ] {
            let lock = Arc::new(WriterLock::new(0_u32));
            let (release, holder) = hold_in_phase(&lock, WriterSite::KeyRotation, phase);
            let waiter = Arc::clone(&lock);
            let text = finishes(move || waiter.lock_bounded(WriterSite::Commit, 20).map(|_| ()))
                .expect_err("must time out")
                .to_string();
            let needle = format!("phase '{}'", phase.as_str());
            assert!(text.contains(&needle), "missing {needle:?} in: {text}");
            assert!(text.contains("site 'key_rotation'"), "{text}");
            release.send(()).expect("release");
            holder.join().expect("holder");
        }
    }

    #[test]
    fn panic_while_held_resets_holder_fields() {
        let lock = WriterLock::new(0_u32);
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let guard = lock.lock(WriterSite::Flush).expect("lock");
            guard.set_phase(WriterPhase::Fsync);
            panic!("simulated failure while held");
        }));
        assert!(unwound.is_err());
        assert_eq!(lock.phase(), WriterPhase::Idle);
        assert_eq!(lock.holder(), 0);
        assert!(lock.lock_bounded(WriterSite::Flush, 50).is_ok());
    }

    fn any_phase() -> impl Strategy<Value = WriterPhase> {
        prop_oneof![
            Just(WriterPhase::Locked),
            Just(WriterPhase::Open),
            Just(WriterPhase::Write),
            Just(WriterPhase::Fsync),
            Just(WriterPhase::Rotate),
        ]
    }

    proptest! {
        /// Invariants I1 and I2: while held, the phase is the last one set and
        /// the holder is known; after the drop, the lock reads idle.
        #[test]
        fn phase_tracks_holder(rounds in prop::collection::vec(prop::collection::vec(any_phase(), 0..6), 1..8)) {
            let lock = WriterLock::new(0_u32);
            for phases in rounds {
                let guard = lock.lock(WriterSite::Flush).expect("lock");
                prop_assert_eq!(lock.phase(), WriterPhase::Locked);
                prop_assert_ne!(lock.holder(), 0);
                for p in phases {
                    guard.set_phase(p);
                    prop_assert_eq!(lock.phase(), p);
                }
                drop(guard);
                prop_assert_eq!(lock.phase(), WriterPhase::Idle);
                prop_assert_eq!(lock.holder(), 0);
            }
        }
    }
}
