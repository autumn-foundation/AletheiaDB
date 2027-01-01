# Node Deletion and Orphaned Edges

What happens to the edges of a node that is deleted or retracted. The Rust API,
the MCP tools, and concurrent writes each have their own rule.

The **low-level Rust** `delete_node` (`src/storage/current.rs`) removes only the
node itself -- any edges where the deleted node is the source or target **and that
existed at the deleting transaction's snapshot** remain in storage as **orphaned
edges**. This edge-preserving behavior is intentional and is retained for
audit/history use cases where callers manage edge cleanup themselves or need to
preserve edge records. A query, `find_neighbors`, or path search skips an endpoint
that no longer exists, and queries do not hop through it (Issue #4263): the live
rows come back, as with `AS OF` now. Use `existing_node` (`src/core/error.rs`) for a
new read that follows edges. The MCP `traverse` tool also leaves the deleted node out,
but a current-state read there still follows the edges behind it.

**Concurrent-write exception (Issue #3416)**: the orphan-preserving behavior applies
only to *pre-existing* edges. Under snapshot isolation, a `delete_node`/`retract_node`
(and symmetrically a `create_edge`) that would orphan an edge **committed by a
concurrent transaction after the deleter's snapshot** now **aborts at commit** with
`TransactionError::ValidationFailed` (MCP `FAILED_PRECONDITION`, non-retriable),
first-committer-wins. The check is symmetric under the commit-serialization
(`historical` write) guard: whichever of the concurrent delete-node / create-edge
pair applies second aborts, so neither ordering can commit a new dangling edge. A
single transaction that both creates an edge and deletes its endpoint is unaffected
(that is the caller's own buffered decision), as are pre-existing edges deleted with
no concurrent writer.

**Recommended (Rust API)**: Use `delete_node_cascade` instead, which atomically
deletes the node and all connected edges, preventing orphans. To decide before acting,
call `db.count_connected_edges(node_id)` to learn how many edges reference a node
(DISTINCT edges -- a self-loop counts once, Issue #3416).

**MCP surface is safe-by-default (Issue #3209)**: The MCP `delete_node` tool mirrors
Cypher's `DETACH DELETE` contract -- it never silently orphans edges:

- If the node has connected edges and `detach` is not `true`, the deletion is
  **refused** and the JSON response reports `connected_edges` (the number of edges
  that would be orphaned), so an LLM/caller can decide.
- Passing `detach: true` performs a cascade-equivalent delete and reports
  `edges_removed`.
- A node with no connected edges deletes cleanly (`edges_removed: 0`).

This guarantees zero silent orphan-creating successes through the MCP surface: an LLM
never receives a `success` response that breaks referential integrity.

Valid-time retraction follows the same contract: `retract_node` (MCP and Rust API,
Issue #3230) refuses with `connected_edges` (distinct edges; a self-loop counts once)
unless `detach: true` / `retract_node_detach` co-retracts the connected edges.
