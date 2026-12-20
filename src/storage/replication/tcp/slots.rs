//! The replication listener's connection table.
//!
//! A connection is *pending* from `accept()` until its `Hello` carries the
//! right token, then *authenticated*. The two states have separate caps, so
//! a peer without the token can never take a slot a replica needs:
//!
//! - At most [`MAX_CONCURRENT_CONNECTIONS`] authenticated sessions. A
//!   connection that authenticates past the cap is closed.
//! - At most [`MAX_PENDING_HANDSHAKES`] pending connections. A new
//!   connection that arrives when the pending set is full closes the oldest
//!   pending one and takes its place, so silent or slow sockets cannot keep
//!   a replica from reaching its handshake.
//!
//! Every registered socket is a clone of the connection's stream, so
//! [`ConnectionTable::close_all`] (server shutdown) and an eviction can shut
//! it down and unblock the connection's thread.

use std::collections::BTreeMap;
use std::net::{Shutdown, TcpStream};
use std::sync::{Mutex, MutexGuard, PoisonError};

use super::{MAX_CONCURRENT_CONNECTIONS, MAX_PENDING_HANDSHAKES};

#[cfg(test)]
mod tests;

/// Identifies one accepted connection. Ids grow with arrival order, so the
/// smallest pending id is the oldest pending connection.
pub(super) type ConnId = u64;

struct Entry {
    stream: TcpStream,
    authenticated: bool,
}

#[derive(Default)]
struct Slots {
    entries: BTreeMap<ConnId, Entry>,
    next_id: ConnId,
}

impl Slots {
    fn count(&self, authenticated: bool) -> usize {
        self.entries
            .values()
            .filter(|e| e.authenticated == authenticated)
            .count()
    }
}

/// The live connections of one replication server.
#[derive(Default)]
pub(super) struct ConnectionTable {
    slots: Mutex<Slots>,
}

impl ConnectionTable {
    /// The table holds no invariant a panicking holder could break halfway
    /// (each method makes one map change), so a poisoned lock is still safe
    /// to use, and refusing to use it would stop the server from closing
    /// sockets on shutdown.
    fn lock(&self) -> MutexGuard<'_, Slots> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Register a newly accepted connection as pending, closing the oldest
    /// pending connection first if the pending set is full. `registered` is
    /// a clone of the connection's stream, used to close it later.
    pub(super) fn admit(&self, registered: TcpStream) -> ConnId {
        let mut slots = self.lock();
        if slots.count(false) >= MAX_PENDING_HANDSHAKES {
            let oldest = slots
                .entries
                .iter()
                .find(|(_, e)| !e.authenticated)
                .map(|(id, _)| *id);
            if let Some(entry) = oldest.and_then(|id| slots.entries.remove(&id)) {
                let _ = entry.stream.shutdown(Shutdown::Both);
            }
        }
        let id = slots.next_id;
        slots.next_id = slots.next_id.wrapping_add(1);
        slots.entries.insert(
            id,
            Entry {
                stream: registered,
                authenticated: false,
            },
        );
        id
    }

    /// Move a pending connection that presented the right token to the
    /// authenticated set. Returns `false` if the connection should close
    /// instead: it was evicted while handshaking, or every session slot is
    /// taken.
    pub(super) fn authenticate(&self, id: ConnId) -> bool {
        let mut slots = self.lock();
        let sessions = slots.count(true);
        match slots.entries.get_mut(&id) {
            Some(entry) if sessions < MAX_CONCURRENT_CONNECTIONS => {
                entry.authenticated = true;
                true
            }
            _ => false,
        }
    }

    /// Forget a connection whose thread is finishing.
    pub(super) fn remove(&self, id: ConnId) {
        self.lock().entries.remove(&id);
    }

    /// Shut down every registered socket (server shutdown).
    pub(super) fn close_all(&self) {
        let mut slots = self.lock();
        for (_, entry) in std::mem::take(&mut slots.entries) {
            let _ = entry.stream.shutdown(Shutdown::Both);
        }
    }
}
