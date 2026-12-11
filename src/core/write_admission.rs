//! Commit-time write admission: a hook that can refuse a transaction for
//! capacity reasons before anything is logged or applied.
//!
//! A tenant's quota (Issue #3365) is enforced here so that it binds on every
//! write surface built on the tenant's database: the `TenantHandle` methods,
//! `TenantHandle::db()`, the tenant-scoped MCP server, and anything else that
//! commits a [`WriteTransaction`](crate::api::transaction::WriteTransaction).
//! Before this hook the quota lived only in the handle's `create_*` methods, so
//! an agent on the tenant's MCP server could write past it without limit.
//!
//! The commit path summarises its buffered operations into a [`WriteDelta`] and
//! asks the installed [`WriteAdmission`] for an [`AdmissionTicket`]. The ticket
//! holds whatever the admission reserved. The commit calls
//! [`AdmissionTicket::commit`] once the write is applied; on any earlier error the
//! ticket is dropped, and its `Drop` must release the reservation.
//!
//! A database with no admission installed (every database outside a
//! `TenantManager`) skips the whole step.

use crate::core::error::Result;

/// The entity-count effect of one transaction's buffered writes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WriteDelta {
    /// `CreateNode` operations in the transaction.
    pub nodes_created: u64,
    /// `DeleteNode` and `RetractNode` operations in the transaction (both
    /// remove the node from current storage).
    pub nodes_deleted: u64,
    /// `CreateEdge` operations in the transaction.
    pub edges_created: u64,
    /// `DeleteEdge` and `RetractEdge` operations in the transaction.
    pub edges_deleted: u64,
    /// `UpdateNode` / `UpdateEdge` operations (each writes a new version).
    pub updates: u64,
}

impl WriteDelta {
    /// Net nodes the transaction adds (0 if it removes more than it adds).
    #[must_use]
    pub const fn net_nodes_added(&self) -> u64 {
        self.nodes_created.saturating_sub(self.nodes_deleted)
    }

    /// Net nodes the transaction removes (0 if it adds more than it removes).
    #[must_use]
    pub const fn net_nodes_removed(&self) -> u64 {
        self.nodes_deleted.saturating_sub(self.nodes_created)
    }

    /// Net edges the transaction adds (0 if it removes more than it adds).
    #[must_use]
    pub const fn net_edges_added(&self) -> u64 {
        self.edges_created.saturating_sub(self.edges_deleted)
    }

    /// Net edges the transaction removes (0 if it adds more than it removes).
    #[must_use]
    pub const fn net_edges_removed(&self) -> u64 {
        self.edges_deleted.saturating_sub(self.edges_created)
    }

    /// Does the transaction create an entity or write a new version? A
    /// transaction that only deletes does not grow storage, so a tenant at its
    /// byte quota can still free space.
    #[must_use]
    pub const fn grows_storage(&self) -> bool {
        self.nodes_created > 0 || self.edges_created > 0 || self.updates > 0
    }
}

/// A reservation taken by [`WriteAdmission::admit`].
///
/// Dropping the ticket without calling [`commit`](Self::commit) must release
/// the reservation: the transaction did not apply.
pub trait AdmissionTicket: Send {
    /// The transaction applied: keep the reservation and record what it freed.
    fn commit(self: Box<Self>);
}

/// Admission control consulted by every commit of a database that has one
/// installed.
///
/// `admit` runs before the commit takes `current_timestamp` or any other
/// write-path lock, so it may read database statistics, but it must not write
/// to the database.
pub trait WriteAdmission: Send + Sync {
    /// Admit (and reserve capacity for) a transaction with this effect, or
    /// refuse it.
    ///
    /// # Errors
    ///
    /// Any error refuses the commit with that error; nothing is logged or
    /// applied.
    fn admit(&self, delta: &WriteDelta) -> Result<Box<dyn AdmissionTicket>>;
}

#[cfg(test)]
mod tests;
