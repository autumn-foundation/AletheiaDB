//! Holding slot for a frame larger than one stripe ring (Issue #4106).
//!
//! A frame must reach the segment in one drain, so that it stays in one
//! group-commit epoch (Issue #3805). While a group-commit commit places its
//! frame, nothing can drain the ring. In Synchronous mode nothing drains it
//! until the append returns. A frame with more entries than the ring has
//! slots therefore cannot go through the ring.
//!
//! Such a frame goes into this slot whole. `ConcurrentWal::drain_all` takes
//! it together with the ring entries, so each drainer treats it the same.
//!
//! # Invariants
//!
//! - I1: The slot holds all entries of one frame, or none.
//! - I2: The slot holds at most one frame. A second frame waits for a drain,
//!   so a slow or dead flusher cannot make the slot grow.
//! - I3: After [`OversizedFrameSlot::close`] returns, no frame enters. A drain
//!   after that call takes everything the slot ever accepted.
//!
//! # Locks
//!
//! The mutex is a leaf lock: no code takes another lock while it holds it. It
//! is held only to move a `Vec`.

use parking_lot::Mutex;

use super::ring_buffer::PendingEntry;

#[derive(Default)]
struct State {
    /// The frame, in LSN order. Empty when the slot is free.
    frame: Vec<PendingEntry>,
    closed: bool,
}

/// Why [`OversizedFrameSlot::try_put`] refused a frame.
pub(crate) enum PutRefused {
    /// Another frame waits for a drain. Returns the refused frame.
    Occupied(Vec<PendingEntry>),
    /// The WAL closed.
    Closed,
}

/// See the module docs.
#[derive(Default)]
pub(crate) struct OversizedFrameSlot {
    state: Mutex<State>,
}

impl OversizedFrameSlot {
    /// Put a whole frame into the slot, if the slot is free.
    pub(crate) fn try_put(&self, frame: Vec<PendingEntry>) -> Result<(), PutRefused> {
        let mut state = self.state.lock();
        if state.closed {
            return Err(PutRefused::Closed);
        }
        if !state.frame.is_empty() {
            return Err(PutRefused::Occupied(frame));
        }
        state.frame = frame;
        Ok(())
    }

    /// Take the frame and free the slot. Returns an empty `Vec` if the slot
    /// is free.
    pub(crate) fn take(&self) -> Vec<PendingEntry> {
        std::mem::take(&mut self.state.lock().frame)
    }

    /// The number of entries in the slot.
    pub(crate) fn len(&self) -> usize {
        self.state.lock().frame.len()
    }

    /// Refuse all later frames. A frame already in the slot stays for the
    /// final drain.
    pub(crate) fn close(&self) {
        self.state.lock().closed = true;
    }
}

#[cfg(test)]
mod tests;
