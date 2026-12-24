//! A recovery hint for a point-in-time read that finds no version.
//!
//! `get_node_at_time` and the other point-in-time tools answer NOT_FOUND
//! both for an id that never existed and for an entity that exists, but not
//! at the requested coordinate. The plain text ("Node not found: Node(0)")
//! does not tell those apart, so an agent spends a `get_node_history` call to
//! learn why. When the entity has history, the hint says so, gives the
//! earliest valid and transaction time, and names the history tool. The code
//! stays NOT_FOUND: only the message and `details` change.

use serde_json::json;

use crate::core::history::EntityHistory;
use crate::core::namespace::{NamespaceScope, namespace_of};
use crate::core::temporal::Timestamp;

use super::error::{McpError, McpErrorCode};

/// `details.reason` of the hint.
pub(super) const REASON: &str = "no_version_at_time";

/// The kind of entity a point-in-time read asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EntityKind {
    /// A node.
    Node,
    /// An edge.
    Edge,
}

impl EntityKind {
    pub(super) const fn noun(self) -> &'static str {
        match self {
            Self::Node => "Node",
            Self::Edge => "Edge",
        }
    }

    pub(super) const fn id_key(self) -> &'static str {
        match self {
            Self::Node => "node_id",
            Self::Edge => "edge_id",
        }
    }

    pub(super) const fn history_tool(self) -> &'static str {
        match self {
            Self::Node => "get_node_history",
            Self::Edge => "get_edge_history",
        }
    }
}

/// The coordinate the caller asked for, as the caller wrote it. A dimension
/// the tool does not take is `"now"`.
#[derive(Debug, Clone, Copy)]
pub(super) struct RequestedTime<'a> {
    /// The requested valid time.
    pub(super) valid_time: &'a str,
    /// The requested transaction time.
    pub(super) transaction_time: &'a str,
}

/// The hint for an entity that has history but no version at `requested`.
///
/// Returns `None`, so the caller keeps the plain NOT_FOUND, when the history
/// is empty or the entity's namespace is outside `scope`: a scoped read must
/// not point at an entity it refuses to show.
pub(super) fn no_version_at_time(
    kind: EntityKind,
    id: u64,
    history: &EntityHistory,
    scope: &NamespaceScope,
    requested: RequestedTime<'_>,
    format: impl Fn(Timestamp) -> String,
) -> Option<McpError> {
    // A namespace is fixed at creation, so any version carries it.
    let first = history.versions.first()?;
    if !scope.contains(&namespace_of(&first.properties)) {
        return None;
    }
    let earliest_valid_from = history
        .versions
        .iter()
        .map(|v| v.temporal.valid_time().start())
        .min()?;
    let earliest_transaction_from = history
        .versions
        .iter()
        .map(|v| v.temporal.transaction_time().start())
        .min()?;
    let (valid_from, recorded_from) = (
        format(earliest_valid_from),
        format(earliest_transaction_from),
    );
    let message = format!(
        "{noun} {id} exists, but has no version at valid time {vt} and transaction time {tt}. \
         Its valid time starts at {valid_from}, and it was first recorded at transaction time \
         {recorded_from}. Call {tool} to list its versions.",
        noun = kind.noun(),
        vt = requested.valid_time,
        tt = requested.transaction_time,
        tool = kind.history_tool(),
    );
    Some(
        McpError::new(McpErrorCode::NotFound, message).details(json!({
            kind.id_key(): id,
            "reason": REASON,
            "earliest_valid_from": valid_from,
            "earliest_transaction_from": recorded_from,
            "history_tool": kind.history_tool(),
        })),
    )
}

#[cfg(test)]
mod tests;
