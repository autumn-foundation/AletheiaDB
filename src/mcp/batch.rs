//! Atomic multi-write batches with local refs (`apply_batch`, Issue #3231).
//!
//! An LLM building a subgraph through the single-op MCP tools must issue one
//! call per write, each its own transaction — a mid-sequence failure leaves a
//! half-built, referentially-inconsistent graph. `apply_batch` accepts an
//! **ordered** array of write operations that commit **all-or-nothing** in a
//! single `WriteTransaction` (one WAL batch append, one GroupCommit fsync),
//! where later operations may reference nodes created earlier in the same
//! batch via symbolic local refs (`"$alias"` or positional `"$0"`), in the
//! spirit of Datomic tempids / XTDB `submit-tx`.
//!
//! # Two-phase execution
//!
//! 1. **Static pre-validation** (no database access): the batch cap, op
//!    shapes, alias/ref resolution (duplicates, forward refs, unknown refs),
//!    per-op timestamps/properties/provenance, v1 scope rules, and
//!    parameter-combination rules are all checked up front. Every rejection
//!    reports a precise `failed_op_index`, and a structurally invalid batch
//!    never opens a transaction (and never burns entity IDs).
//! 2. **Execution**: one `db.write(|tx| ...)` closure issues the operations
//!    in order. Any failure aborts the whole transaction (drop-rollback —
//!    nothing was applied, nothing is ever visible to concurrent readers) and
//!    reports the failing op index. Commit-phase failures (conflicts,
//!    constraint violations) also abort atomically.
//!
//! # v1 scope (documented limitations)
//!
//! - Later ops may **reference** batch-created nodes as edge endpoints, but
//!   may not **update/delete/re-write** a batch-created entity: the core
//!   transaction's update/delete paths read committed storage, not the write
//!   buffer (read-your-writes inside an uncommitted batch is explicitly out
//!   of scope for #3231). Such ops are rejected up front with a clear error.
//! - At most one write per committed entity per batch (a second write to the
//!   same node/edge id is rejected — the second op would act on a stale read
//!   of the pre-batch state).
//! - Delete results carry no `version_id` (tombstone versions are allocated
//!   at apply time inside the commit path and are not surfaced by the
//!   transaction API).
//! - A batch-created edge removed by a later `delete_node` + `detach: true`
//!   of one of its endpoints is elided from the transaction entirely (its
//!   per-op result reports `removed_by_delete_at_index`): the committed
//!   record matches the batch's atomic net effect, and no history is written
//!   for an edge that never existed outside the batch.

#![warn(clippy::too_many_lines)]

use std::collections::HashMap;

use rmcp::model::CallToolResult;
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::api::transaction::{ReadOps, WriteOps, WriteRequestOptions};
use crate::core::error::Error;
use crate::core::provenance::Provenance;
use crate::core::temporal::Timestamp;
use crate::core::{EdgeId, NodeId, PropertyMap};

use super::error::{McpError, McpErrorCode};
use super::server::AletheiaMcpServer;
use super::tool_error::{ToolError, ToolResult, ToolResultExt};
use super::tools::ProvenanceRequest;

// ============================================================================
// Request types
// ============================================================================

/// Request to apply an ordered batch of write operations atomically.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct ApplyBatchRequest {
    /// Ordered list of write operations. The whole batch commits
    /// all-or-nothing; operations may reference nodes created earlier in the
    /// same batch via `"$alias"` (a `ref` supplied on a `create_node` op) or
    /// positionally via `"$<index>"`.
    ///
    /// Kept as raw JSON values so that a malformed operation can be rejected
    /// with its precise array index (`failed_op_index`); the advertised JSON
    /// schema is the typed [`BatchOperation`] shape.
    #[schemars(
        with = "Vec<BatchOperation>",
        description = "Ordered list of write operations, applied atomically (all-or-nothing). \
                       Each element is a tagged object whose `op` field selects the operation: \
                       create_node, create_edge, update_node, update_edge, delete_node, \
                       delete_edge. Edge endpoints (and only endpoints) may reference nodes \
                       created earlier in the same batch via '$alias' (see create_node's `ref`) \
                       or positional '$<index>' local references."
    )]
    pub operations: Vec<serde_json::Value>,
}

/// A node endpoint reference: either a committed numeric node id, or a local
/// reference string (`"$alias"` / positional `"$<index>"`) naming a node
/// created earlier in the same batch.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum BatchNodeRef {
    /// A committed node id.
    Id(u64),
    /// A `"$alias"` or positional `"$<index>"` local reference to a node
    /// created earlier in the same batch.
    Ref(String),
}

/// One write operation inside an `apply_batch` request, tagged by `op`.
///
/// Each variant mirrors the corresponding single-op MCP tool's request
/// fields, including the optional #3221 `valid_time` and #3224 `provenance`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum BatchOperation {
    /// Create a node. An optional `ref` alias makes the new node addressable
    /// by later edge operations in the same batch as `"$<ref>"`.
    CreateNode {
        /// The label/type of the node (e.g., "Person").
        #[schemars(description = "The label/type of the node (e.g., 'Person')")]
        label: String,
        /// Properties to set on the node as key-value pairs.
        #[schemars(description = "Properties to set on the node as key-value pairs. \
                           Values: string, number, boolean, null, or an array of these. \
                           The tool refuses a JSON object.")]
        properties: Option<HashMap<String, serde_json::Value>>,
        /// Optional valid time (ISO 8601 or microseconds since epoch).
        #[schemars(
            description = "Optional valid time: when this fact became true in the real world \
                           (ISO 8601 / RFC 3339 or integer microseconds since epoch). Omit to \
                           default to the transaction time."
        )]
        valid_time: Option<String>,
        /// Optional write-time provenance bundle.
        #[schemars(
            description = "Optional write-time provenance bundle (source, confidence, note, \
                           correlation_id)"
        )]
        provenance: Option<ProvenanceRequest>,
        /// Optional alias for referencing this node later in the batch.
        #[serde(rename = "ref")]
        #[schemars(
            description = "Optional alias for this new node; later operations in the same batch \
                           may reference it as '$<ref>' wherever a node id is accepted as an \
                           edge endpoint. Must be unique within the batch, must not start with \
                           '$', and must not be purely numeric (numeric refs are reserved for \
                           positional '$<index>' references)."
        )]
        alias: Option<String>,
    },
    /// Create an edge. `source_id`/`target_id` accept committed node ids and
    /// local refs interchangeably.
    CreateEdge {
        /// Source endpoint: committed node id or local ref.
        #[schemars(
            description = "Source node: a committed node id (integer) or a '$ref' local \
                           reference to a node created earlier in this batch"
        )]
        source_id: BatchNodeRef,
        /// Target endpoint: committed node id or local ref.
        #[schemars(
            description = "Target node: a committed node id (integer) or a '$ref' local \
                           reference to a node created earlier in this batch"
        )]
        target_id: BatchNodeRef,
        /// The label/type of the edge (e.g., "KNOWS").
        #[schemars(description = "The label/type of the edge (e.g., 'KNOWS')")]
        label: String,
        /// Properties to set on the edge as key-value pairs.
        #[schemars(description = "Properties to set on the edge as key-value pairs. \
                           Values: string, number, boolean, null, or an array of these. \
                           The tool refuses a JSON object.")]
        properties: Option<HashMap<String, serde_json::Value>>,
        /// Optional valid time (ISO 8601 or microseconds since epoch).
        #[schemars(
            description = "Optional valid time: when this relationship became true in the real \
                           world (ISO 8601 / RFC 3339 or integer microseconds since epoch). Omit \
                           to default to the transaction time."
        )]
        valid_time: Option<String>,
        /// Optional write-time provenance bundle.
        #[schemars(
            description = "Optional write-time provenance bundle (source, confidence, note, \
                           correlation_id)"
        )]
        provenance: Option<ProvenanceRequest>,
    },
    /// Update a committed node's properties (PATCH-merge semantics, like the
    /// single-op `update_node` tool). v1 rejects updating a node created in
    /// the same batch.
    UpdateNode {
        /// The committed node id to update (local refs are rejected in v1).
        #[schemars(
            description = "The committed node id to update. Updating a node created in the same \
                           batch ('$ref') is not supported in v1."
        )]
        node_id: BatchNodeRef,
        /// Properties to merge into the node.
        #[schemars(
            description = "Properties to set. The tool merges them with the existing properties. A key \
                           that you do not give keeps its value. Values: string, number, boolean, \
                           null, or an array of these. \
                           The tool refuses a JSON object."
        )]
        properties: HashMap<String, serde_json::Value>,
        /// Optional valid time (ISO 8601 or microseconds since epoch).
        #[schemars(
            description = "Optional valid time: when this update became true in the real world \
                           (ISO 8601 / RFC 3339 or integer microseconds since epoch)"
        )]
        valid_time: Option<String>,
        /// Optional write-time provenance bundle for this version.
        #[schemars(description = "Optional write-time provenance bundle for this version")]
        provenance: Option<ProvenanceRequest>,
    },
    /// Update a committed edge's properties (PATCH-merge semantics).
    UpdateEdge {
        /// The committed edge id to update.
        #[schemars(description = "The committed edge id to update")]
        edge_id: u64,
        /// Properties to merge into the edge.
        #[schemars(
            description = "Properties to set. The tool merges them with the existing properties. A key \
                           that you do not give keeps its value. Values: string, number, boolean, \
                           null, or an array of these. \
                           The tool refuses a JSON object."
        )]
        properties: HashMap<String, serde_json::Value>,
        /// Optional valid time (ISO 8601 or microseconds since epoch).
        #[schemars(
            description = "Optional valid time: when this update became true in the real world \
                           (ISO 8601 / RFC 3339 or integer microseconds since epoch)"
        )]
        valid_time: Option<String>,
        /// Optional write-time provenance bundle for this version.
        #[schemars(description = "Optional write-time provenance bundle for this version")]
        provenance: Option<ProvenanceRequest>,
    },
    /// Delete a committed node, honoring the #3209 safe-by-default DETACH
    /// contract against committed *and* batch-created edges.
    DeleteNode {
        /// The committed node id to delete (local refs are rejected in v1).
        #[schemars(
            description = "The committed node id to delete. Deleting a node created in the same \
                           batch ('$ref') is not supported in v1."
        )]
        node_id: BatchNodeRef,
        /// When true, also remove all connected edges (committed and
        /// batch-created). When false/omitted, the batch is refused if the
        /// node has connected edges at this point in the batch.
        #[schemars(
            description = "When true, also delete all edges connected to the node at this point \
                           in the batch (including edges created earlier in the batch). When \
                           false/omitted, the whole batch is refused if the node has connected \
                           edges, reporting connected_edges."
        )]
        detach: Option<bool>,
        /// Optional valid time. Not supported together with `detach: true`.
        #[schemars(
            description = "Optional valid time that dates the deletion record (ISO 8601 / RFC \
                           3339 or integer microseconds since epoch). It does not keep the fact \
                           readable before this time: to record when the fact ended, use the \
                           retract_node tool. Not supported together with detach:true (cascade \
                           delete does not support backdating)."
        )]
        valid_time: Option<String>,
    },
    /// Delete a committed edge.
    DeleteEdge {
        /// The committed edge id to delete.
        #[schemars(description = "The committed edge id to delete")]
        edge_id: u64,
        /// Optional valid time (ISO 8601 or microseconds since epoch).
        #[schemars(
            description = "Optional valid time that dates the deletion record (ISO 8601 / RFC \
                           3339 or integer microseconds since epoch). It does not keep the \
                           relationship readable before this time: to record when it ended, use \
                           the retract_edge tool."
        )]
        valid_time: Option<String>,
    },
    /// Compare-and-set a committed node's properties, conditional on its head
    /// still being `expected_version` (DBOS Phase 3e). Full-replace semantics
    /// (like the single-op `compare_and_set_node`): the provided map becomes the
    /// node's entire property state. A stale version aborts the WHOLE batch
    /// (all-or-nothing) with `FAILED_PRECONDITION` and zero writes — letting a
    /// step-record batch be atomically fenced on the owning run's version.
    CompareAndSetNode {
        /// The committed node id to compare-and-set (local `$refs` are rejected
        /// in v1, like update/delete).
        #[schemars(
            description = "The committed node id to compare-and-set. A node created in the same \
                           batch ('$ref') is not supported in v1."
        )]
        node_id: BatchNodeRef,
        /// The version the node's committed head must still be for the write to
        /// apply.
        #[schemars(
            description = "The version id the node's committed head must still equal; if it has \
                           advanced (e.g. a successor stole the run), the whole batch aborts."
        )]
        expected_version: u64,
        /// Full-replacement properties (NOT a PATCH merge).
        #[schemars(
            description = "Full replacement property map (not merged): the node's entire property \
                           state is replaced with these key-value pairs. Values: string, number, \
                           boolean, null, or an array of these. The tool refuses a JSON object."
        )]
        properties: Option<HashMap<String, serde_json::Value>>,
        /// Optional valid time (ISO 8601 or microseconds since epoch).
        #[schemars(
            description = "Optional valid time: when this update became true in the real world \
                           (ISO 8601 / RFC 3339 or integer microseconds since epoch)"
        )]
        valid_time: Option<String>,
        /// Optional write-time provenance bundle for this version.
        #[schemars(description = "Optional write-time provenance bundle for this version")]
        provenance: Option<ProvenanceRequest>,
    },
}

// ============================================================================
// Phase 1 — static pre-validation output
// ============================================================================

/// A node endpoint after static ref resolution.
#[derive(Debug, Clone, Copy)]
enum ResolvedNode {
    /// A validated, committed node id.
    Committed(NodeId),
    /// A batch-local node, identified by the index of the `create_node` op
    /// that defines it. The real `NodeId` exists once that op executes.
    Local(usize),
}

/// The parsed properties, valid time, and provenance of a write op.
struct WriteFields {
    properties: PropertyMap,
    valid_from: Option<Timestamp>,
    provenance: Option<Provenance>,
}

impl WriteFields {
    /// The core write options for this op.
    fn options(&self) -> WriteRequestOptions {
        write_options(self.valid_from, self.provenance.clone())
    }
}

/// A fully pre-validated operation, ready to execute inside the transaction.
enum PlannedOp {
    CreateNode {
        label: String,
        fields: WriteFields,
        alias: Option<String>,
    },
    CreateEdge {
        source: ResolvedNode,
        target: ResolvedNode,
        label: String,
        fields: WriteFields,
        /// When set, a later `delete_node` + `detach: true` op (at this
        /// index) removes one of this edge's committed endpoints: the edge is
        /// elided from the transaction (see module docs).
        annihilated_by: Option<usize>,
    },
    UpdateNode {
        node_id: NodeId,
        fields: WriteFields,
    },
    UpdateEdge {
        edge_id: EdgeId,
        fields: WriteFields,
    },
    DeleteNode {
        node_id: NodeId,
        detach: bool,
        valid_from: Option<Timestamp>,
    },
    DeleteEdge {
        edge_id: EdgeId,
        valid_from: Option<Timestamp>,
    },
    CompareAndSetNode {
        node_id: NodeId,
        expected_version: crate::core::id::VersionId,
        fields: WriteFields,
    },
}

/// A phase-1 result. The error is boxed to keep the happy path small
/// (clippy `result_large_err`).
type PlanResult<T> = Result<T, ToolError>;

/// The per-op results (input order) and the alias -> real-id map.
type BatchOutput = (
    Vec<serde_json::Value>,
    serde_json::Map<String, serde_json::Value>,
);

// ============================================================================
// Phase 2 — execution failure carrier
// ============================================================================

/// Closure error carrying the failing op index out of `db.write`.
///
/// Commit-phase errors (validation, conflicts, constraints) arrive through
/// the `From<Error>` impl `db.write` requires and carry no op index
/// (`failed_op_index` is reported as JSON `null` for those).
enum BatchAbort {
    /// An operation failed with a database error at its op index.
    Op { index: usize, source: Error },
    /// The #3209 safe-by-default refusal: the node targeted by the
    /// `delete_node` op at `index` still has connected edges (committed
    /// and/or batch-created) and `detach` was not passed.
    Refused {
        index: usize,
        node_id: u64,
        connected_edges: usize,
    },
    /// A `delete_node` + `detach: true` cascade would discard an edge update
    /// made earlier in this batch — rejected rather than silently dropping
    /// the update (commit validation would abort the batch anyway, with a
    /// less precise error).
    UpdatedEdgeCascade {
        index: usize,
        edge_id: u64,
        node_id: u64,
        updated_at_index: usize,
    },
    /// The op targets a committed edge that an earlier `delete_node` +
    /// `detach: true` cascade in this batch already removed.
    EdgeRemovedByCascade {
        index: usize,
        edge_id: u64,
        removed_at_index: usize,
    },
    /// The op at `index` targets a committed integer id that a `create_node`/
    /// `create_edge` earlier in THIS batch allocated — a guessed-id write
    /// against an entity not yet committed. This is the documented v1-scope
    /// rejection ("no update/delete of batch-created refs") that the static
    /// `$alias`/`$<index>` prevalidation enforces for the ref *spelling*
    /// (`batch_committed_node`); enforced explicitly here for the integer-id
    /// form because buffer-aware transaction reads (Issue #3417) no longer
    /// surface it incidentally as `NOT_FOUND`.
    BatchCreatedRefWrite {
        index: usize,
        entity: &'static str,
        id: u64,
        created_at_index: usize,
        verb: &'static str,
    },
    /// A commit-phase failure (no attributable op index).
    Commit { source: Error },
    /// An internal invariant breach in the batch handler itself (never the
    /// caller's fault) — reported as `INTERNAL`, not as a caller-fault code.
    Internal { index: usize, message: String },
}

impl From<Error> for BatchAbort {
    fn from(source: Error) -> Self {
        BatchAbort::Commit { source }
    }
}

/// Batch-local adjacency ledger entry for an edge created in this batch.
struct BatchEdge {
    source: NodeId,
    target: NodeId,
    annihilated_by: Option<usize>,
}

impl BatchEdge {
    fn touches(&self, node: NodeId) -> bool {
        self.source == node || self.target == node
    }

    /// Whether the edge still (logically) exists when the op at `index`
    /// executes: it has not been removed by an earlier detach-delete.
    fn alive_at(&self, index: usize) -> bool {
        match self.annihilated_by {
            None => true,
            Some(k) => k >= index,
        }
    }
}

// ============================================================================
// Handler
// ============================================================================

impl AletheiaMcpServer {
    /// Apply an ordered batch of write operations atomically (Issue #3231).
    ///
    /// See the [module docs](self) for the contract; returns the JSON
    /// response as a string, like the other typed tool wrappers.
    ///
    /// The request already holds the raw operation values, so they move
    /// straight into the run: no round trip through a `serde_json::Value`.
    pub fn apply_batch(&self, req: ApplyBatchRequest) -> String {
        Self::extract_text(self.run_apply_batch(req).into_call_result())
    }

    /// Single dispatch entry for the `apply_batch` tool.
    pub(crate) fn handle_apply_batch(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_apply_batch(req))
            .into_call_result()
    }

    /// Run a parsed batch: the one path both entry points share.
    fn run_apply_batch(&self, req: ApplyBatchRequest) -> ToolResult<CallToolResult> {
        // AUTHZ SEAM: a future authorization check / principal stamp for
        // batched writes belongs here — one choke point before any operation
        // is parsed, validated, or executed.

        // Phase 1: static pre-validation. No database access; a rejected
        // batch never opens a transaction and never burns entity IDs.
        let planned = self.prevalidate_batch(req.operations)?;

        // An empty batch is a harmless, idempotent no-op success.
        if planned.is_empty() {
            return Ok(self.success_json(json!({
                "success": true,
                "operation_count": 0,
                "results": [],
                "ref_map": {}
            })));
        }

        // Principal-only, from the session (Issue #3427).
        let deleted_by = self.parse_opt_provenance(None)?;

        // Phase 2: execute all operations in one write transaction. Any
        // error rolls the whole transaction back (drop-rollback): none of
        // the batch's writes are ever applied or visible.
        let outcome = self.db().write(|tx| -> Result<BatchOutput, BatchAbort> {
            BatchRun::new(tx, planned.len(), deleted_by).run(&planned)
        });

        let (results, ref_map) = outcome.map_err(|abort| self.batch_abort_result(abort))?;
        {
            // Built by hand: `json!` would serialize `results` and
            // `ref_map` into fresh copies instead of moving them.
            let mut body = serde_json::Map::new();
            body.insert("success".to_owned(), true.into());
            body.insert("operation_count".to_owned(), planned.len().into());
            body.insert("results".to_owned(), serde_json::Value::Array(results));
            body.insert("ref_map".to_owned(), serde_json::Value::Object(ref_map));
            Ok(self.success_json(serde_json::Value::Object(body)))
        }
    }

    // ------------------------------------------------------------------
    // Phase 1: static pre-validation
    // ------------------------------------------------------------------

    /// Statically validate the raw operation array into executable
    /// [`PlannedOp`]s, or produce the structured rejection.
    ///
    fn prevalidate_batch(
        &self,
        raw_ops: Vec<serde_json::Value>,
    ) -> Result<Vec<PlannedOp>, ToolError> {
        self.check_batch_size(raw_ops.len())?;
        let ops = self.parse_batch_ops(raw_ops)?;
        let aliases = self.collect_batch_aliases(&ops)?;
        let mut planner = BatchPlanner::new(self, &ops, aliases);
        let mut planned = Vec::with_capacity(ops.len());
        for (index, op) in ops.iter().enumerate() {
            planned.push(planner.plan(index, op)?);
        }
        planner.mark_annihilated_edges(&mut planned)?;
        Ok(planned)
    }

    /// Reject a batch over the per-call cap (Issue #3226: echo the limit).
    fn check_batch_size(&self, submitted: usize) -> Result<(), ToolError> {
        let limit = self.max_batch_operations;
        if submitted <= limit {
            return Ok(());
        }
        Err(self.error_result(
            McpError::new(
                McpErrorCode::InvalidArgument,
                format!(
                    "Batch of {submitted} operations exceeds the maximum of {limit} per \
                     apply_batch call; split it into smaller batches."
                ),
            )
            .details(json!({
                "limit": limit,
                "submitted": submitted,
                // No single op is at fault; null keeps the details shape
                // uniform with every other apply_batch error.
                "failed_op_index": serde_json::Value::Null
            })),
        ))
    }

    /// Parse each op on its own, so a malformed op reports its index.
    ///
    /// `raw_ops` is owned, so each op moves into `from_value` with no clone.
    fn parse_batch_ops(
        &self,
        raw_ops: Vec<serde_json::Value>,
    ) -> Result<Vec<BatchOperation>, ToolError> {
        let mut ops = Vec::with_capacity(raw_ops.len());
        for (index, raw) in raw_ops.into_iter().enumerate() {
            match serde_json::from_value::<BatchOperation>(raw) {
                Ok(op) => ops.push(op),
                Err(e) => {
                    return Err(self.batch_invalid(
                        index,
                        format!("Invalid operation at index {index}: {e}"),
                        serde_json::Map::new(),
                    ));
                }
            }
        }
        Ok(ops)
    }

    /// Collect the `ref` aliases of the `create_node` ops and validate them.
    fn collect_batch_aliases<'o>(
        &self,
        ops: &'o [BatchOperation],
    ) -> Result<HashMap<&'o str, usize>, ToolError> {
        let mut aliases: HashMap<&str, usize> = HashMap::new();
        for (index, op) in ops.iter().enumerate() {
            let BatchOperation::CreateNode {
                alias: Some(alias), ..
            } = op
            else {
                continue;
            };
            if let Some(message) = alias_rule_violation(index, alias) {
                return Err(self.batch_invalid(index, message, serde_json::Map::new()));
            }
            if let Some(&first) = aliases.get(alias.as_str()) {
                let mut details = serde_json::Map::new();
                details.insert("ref".to_string(), json!(alias));
                details.insert("first_defined_at_index".to_string(), json!(first));
                return Err(self.batch_invalid(
                    index,
                    format!(
                        "Operation {index}: duplicate `ref` \"{alias}\" \
                         (first defined at operation {first})"
                    ),
                    details,
                ));
            }
            aliases.insert(alias.as_str(), index);
        }
        Ok(aliases)
    }

    /// Build the structured `INVALID_ARGUMENT` rejection for a specific op.
    fn batch_invalid(
        &self,
        index: usize,
        message: String,
        mut details: serde_json::Map<String, serde_json::Value>,
    ) -> ToolError {
        details.insert("failed_op_index".to_string(), json!(index));
        self.error_result(
            McpError::new(McpErrorCode::InvalidArgument, message)
                .details(serde_json::Value::Object(details)),
        )
    }

    /// Parse an op's optional `valid_time`.
    fn batch_valid_time(
        &self,
        index: usize,
        valid_time: &Option<String>,
    ) -> Result<Option<Timestamp>, ToolError> {
        match valid_time {
            None => Ok(None),
            Some(s) => match self.parse_timestamp(s) {
                Ok(ts) => Ok(Some(ts)),
                Err(e) => Err(self.batch_invalid(
                    index,
                    format!("Operation {index}: invalid valid_time: {e}"),
                    serde_json::Map::new(),
                )),
            },
        }
    }

    /// Convert an op's optional properties object.
    fn batch_properties(
        &self,
        index: usize,
        properties: Option<&HashMap<String, serde_json::Value>>,
    ) -> Result<PropertyMap, ToolError> {
        match properties {
            None => Ok(PropertyMap::default()),
            Some(p) => crate::core::property::json::json_to_property_map(p).map_err(|e| {
                // A property-KEY interner-cap breach is a typed
                // `StorageError::CapacityExceeded` (configurable interner cap,
                // Issue #3716) that must render the SAME structured
                // `FAILED_PRECONDITION` envelope the single-op create_node/HTTP
                // surfaces emit — naming `persistence.max_interned_strings` with
                // `{resource, current, limit}` details — not the generic
                // `INVALID_ARGUMENT` this path previously flattened it to (Issue
                // #3723). It is routed through `batch_db_error` (which reuses the
                // same `McpError::from_db_error` mapping create_node uses) so the
                // envelope is identical, plus the batch's `failed_op_index`.
                //
                // This runs in Phase 1 static pre-validation, before any
                // transaction opens, so a breach leaves ZERO writes (all-or-
                // nothing is trivially preserved). Every other property error
                // (bad value, recursion depth) stays a caller-fault
                // `INVALID_ARGUMENT`, preserving prior behavior.
                if matches!(
                    &e,
                    Error::Storage(crate::core::error::StorageError::CapacityExceeded { .. })
                ) {
                    self.batch_db_error(Some(index), &e)
                } else {
                    let (message, details) = Self::property_error_parts(&e);
                    self.batch_invalid(index, format!("Operation {index}: {message}"), details)
                }
            }),
        }
    }

    /// Validate an op's optional provenance bundle (Issue #3224 semantics:
    /// an all-absent bundle is normalized to `None`).
    ///
    /// Deliberately routes through [`Self::parse_opt_provenance`] — the SAME
    /// helper every single-op tool uses — so a future principal stamp on the
    /// provenance path (#3350 authn/RBAC) lands in exactly one place. Only
    /// the error is re-shaped here, to carry the batch's `failed_op_index`.
    fn batch_provenance(
        &self,
        index: usize,
        provenance: Option<ProvenanceRequest>,
    ) -> Result<Option<Provenance>, ToolError> {
        self.parse_opt_provenance(provenance).map_err(|result| {
            let text = Self::extract_text(result.into_result());
            let detail = serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
                .unwrap_or(text);
            self.batch_invalid(
                index,
                format!("Operation {index}: {detail}"),
                serde_json::Map::new(),
            )
        })
    }

    /// Resolve an edge-endpoint reference statically.
    fn batch_resolve_ref(
        &self,
        index: usize,
        node_ref: &BatchNodeRef,
        aliases: &HashMap<&str, usize>,
        ops: &[BatchOperation],
        deleted_nodes: &HashMap<u64, (usize, bool)>,
    ) -> Result<ResolvedNode, ToolError> {
        match node_ref {
            BatchNodeRef::Id(id) => {
                let node_id = NodeId::new(*id).map_err(|e| {
                    self.batch_invalid(
                        index,
                        format!("Operation {index}: {e}"),
                        serde_json::Map::new(),
                    )
                })?;
                // Referencing a node this batch already deleted can never
                // commit (validation would abort at commit time); reject it
                // here with the precise index instead.
                if let Some(&(deleted_at, _)) = deleted_nodes.get(id) {
                    let mut details = serde_json::Map::new();
                    details.insert("node_id".to_string(), json!(id));
                    details.insert("deleted_at_index".to_string(), json!(deleted_at));
                    return Err(self.batch_invalid(
                        index,
                        format!(
                            "Operation {index}: references node {id}, which operation \
                             {deleted_at} deletes earlier in this batch"
                        ),
                        details,
                    ));
                }
                Ok(ResolvedNode::Committed(node_id))
            }
            BatchNodeRef::Ref(s) => {
                let Some(name) = s.strip_prefix('$') else {
                    return Err(self.batch_invalid(
                        index,
                        format!(
                            "Operation {index}: node reference \"{s}\" must be an integer node \
                             id or a local reference starting with '$'"
                        ),
                        serde_json::Map::new(),
                    ));
                };
                // Caller-supplied aliases first; purely numeric names are
                // positional indices (aliases are validated non-numeric).
                // The positional form is all-ASCII-digits only, so "$+5"
                // never silently parses positionally (usize::from_str would
                // accept a leading '+') — it falls through to the
                // unknown-ref error. Leading zeros are fine: "$007" == "$7".
                let defined_at = if let Some(&d) = aliases.get(name) {
                    Some(d)
                } else if !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) {
                    name.parse::<usize>()
                        .ok()
                        .and_then(|p| (p < ops.len()).then_some(p))
                } else {
                    None
                };
                let Some(defined_at) = defined_at else {
                    let mut details = serde_json::Map::new();
                    details.insert("ref".to_string(), json!(s));
                    return Err(self.batch_invalid(
                        index,
                        format!(
                            "Operation {index}: unknown local reference \"{s}\" (no create_node \
                             in this batch defines it)"
                        ),
                        details,
                    ));
                };
                if !matches!(ops[defined_at], BatchOperation::CreateNode { .. }) {
                    let mut details = serde_json::Map::new();
                    details.insert("ref".to_string(), json!(s));
                    details.insert("defined_at_index".to_string(), json!(defined_at));
                    return Err(self.batch_invalid(
                        index,
                        format!(
                            "Operation {index}: local reference \"{s}\" points at operation \
                             {defined_at}, which is not a create_node"
                        ),
                        details,
                    ));
                }
                if defined_at >= index {
                    let mut details = serde_json::Map::new();
                    details.insert("ref".to_string(), json!(s));
                    details.insert("defined_at_index".to_string(), json!(defined_at));
                    return Err(self.batch_invalid(
                        index,
                        format!(
                            "Operation {index}: forward reference \"{s}\" — the node it names \
                             is only created later, at operation {defined_at}; reorder the \
                             batch so creations precede references"
                        ),
                        details,
                    ));
                }
                Ok(ResolvedNode::Local(defined_at))
            }
        }
    }

    /// Validate a committed-node target for update/delete ops: local refs
    /// are a documented v1 rejection, and each committed entity accepts at
    /// most one write per batch.
    fn batch_committed_node(
        &self,
        index: usize,
        node_ref: &BatchNodeRef,
        verb: &str,
        written_nodes: &mut HashMap<u64, usize>,
    ) -> Result<NodeId, ToolError> {
        let id = match node_ref {
            BatchNodeRef::Id(id) => *id,
            // Only '$'-prefixed strings are local refs and get the v1-scope
            // message; any other string (e.g. a quoted number like "123") is
            // a plain type error, reported as such.
            BatchNodeRef::Ref(s) if s.starts_with('$') => {
                let mut details = serde_json::Map::new();
                details.insert("ref".to_string(), json!(s));
                return Err(self.batch_invalid(
                    index,
                    format!(
                        "Operation {index}: cannot {verb} \"{s}\" — updating or deleting a node \
                         created in the same batch is not supported in v1. Commit the creation \
                         first, then {verb} it in a follow-up call."
                    ),
                    details,
                ));
            }
            BatchNodeRef::Ref(s) => {
                return Err(self.batch_invalid(
                    index,
                    format!(
                        "Operation {index}: node_id must be an integer node id, got string \
                         \"{s}\""
                    ),
                    serde_json::Map::new(),
                ));
            }
        };
        let node_id = NodeId::new(id).map_err(|e| {
            self.batch_invalid(
                index,
                format!("Operation {index}: {e}"),
                serde_json::Map::new(),
            )
        })?;
        if let Some(&first) = written_nodes.get(&id) {
            let mut details = serde_json::Map::new();
            details.insert("node_id".to_string(), json!(id));
            details.insert("first_write_op_index".to_string(), json!(first));
            return Err(self.batch_invalid(
                index,
                format!(
                    "Operation {index}: node {id} is already written by operation {first}; a \
                     batch accepts at most one write per committed entity (the second write \
                     would act on a stale read of the pre-batch state)"
                ),
                details,
            ));
        }
        written_nodes.insert(id, index);
        Ok(node_id)
    }

    /// Validate a committed-edge target for update/delete ops (one write per
    /// committed entity per batch).
    fn batch_committed_edge(
        &self,
        index: usize,
        id: u64,
        written_edges: &mut HashMap<u64, usize>,
    ) -> Result<EdgeId, ToolError> {
        let edge_id = EdgeId::new(id).map_err(|e| {
            self.batch_invalid(
                index,
                format!("Operation {index}: {e}"),
                serde_json::Map::new(),
            )
        })?;
        if let Some(&first) = written_edges.get(&id) {
            let mut details = serde_json::Map::new();
            details.insert("edge_id".to_string(), json!(id));
            details.insert("first_write_op_index".to_string(), json!(first));
            return Err(self.batch_invalid(
                index,
                format!(
                    "Operation {index}: edge {id} is already written by operation {first}; a \
                     batch accepts at most one write per committed entity (the second write \
                     would act on a stale read of the pre-batch state)"
                ),
                details,
            ));
        }
        written_edges.insert(id, index);
        Ok(edge_id)
    }

    // ------------------------------------------------------------------
    // Error mapping (#3234 contract)
    // ------------------------------------------------------------------

    /// Map a [`BatchAbort`] to the structured error response. Every shape
    /// carries `details.failed_op_index` (JSON `null` for commit-phase
    /// failures, which have no attributable op).
    fn batch_abort_result(&self, abort: BatchAbort) -> ToolError {
        match abort {
            BatchAbort::Op { index, source } => self.batch_db_error(Some(index), &source),
            BatchAbort::Commit { source } => self.batch_db_error(None, &source),
            BatchAbort::Internal { index, message } => self.error_result(
                McpError::new(McpErrorCode::Internal, message)
                    .details(json!({ "failed_op_index": index })),
            ),
            BatchAbort::Refused {
                index,
                node_id,
                connected_edges,
            } => {
                // The #3209 refusal in the #3234 structured shape, with the
                // batch's failed_op_index added and the legacy top-level
                // fields preserved (mirrors handle_delete_node).
                let message = format!(
                    "Operation {index}: node {node_id} has {connected_edges} connected edge(s) \
                     at this point in the batch; refusing to delete. Pass `detach: true` on \
                     this operation to delete the node and its connected edges, or remove the \
                     edges first. The whole batch was rolled back."
                );
                let mut top_level = serde_json::Map::new();
                top_level.insert("success".to_string(), json!(false));
                top_level.insert("node_id".to_string(), json!(node_id));
                top_level.insert("connected_edges".to_string(), json!(connected_edges));
                top_level.insert("detach_required".to_string(), json!(true));
                Self::error_result_with_top_level(
                    McpError::new(McpErrorCode::FailedPrecondition, message).details(json!({
                        "failed_op_index": index,
                        "node_id": node_id,
                        "connected_edges": connected_edges,
                        "detach_required": true
                    })),
                    top_level,
                )
            }
            BatchAbort::UpdatedEdgeCascade {
                index,
                edge_id,
                node_id,
                updated_at_index,
            } => self.error_result(
                McpError::new(
                    McpErrorCode::FailedPrecondition,
                    format!(
                        "Operation {index}: detach-deleting node {node_id} would discard the \
                         update to edge {edge_id} made by operation {updated_at_index}; remove \
                         either the update or the delete. The whole batch was rolled back."
                    ),
                )
                .details(json!({
                    "failed_op_index": index,
                    "node_id": node_id,
                    "edge_id": edge_id,
                    "updated_at_index": updated_at_index
                })),
            ),
            BatchAbort::EdgeRemovedByCascade {
                index,
                edge_id,
                removed_at_index,
            } => self.error_result(
                McpError::new(
                    McpErrorCode::FailedPrecondition,
                    format!(
                        "Operation {index}: edge {edge_id} was already removed earlier in this \
                         batch by the detach delete at operation {removed_at_index}. The whole \
                         batch was rolled back."
                    ),
                )
                .details(json!({
                    "failed_op_index": index,
                    "edge_id": edge_id,
                    "removed_at_index": removed_at_index
                })),
            ),
            // Mirrors the static `$alias` prevalidation in
            // `batch_committed_node`: same INVALID_ARGUMENT code and the same
            // "created in the same batch is not supported in v1" phrasing, for
            // the guessed integer-id form.
            BatchAbort::BatchCreatedRefWrite {
                index,
                entity,
                id,
                created_at_index,
                verb,
            } => {
                let mut details = serde_json::Map::new();
                details.insert("failed_op_index".to_string(), json!(index));
                details.insert(format!("{entity}_id"), json!(id));
                details.insert("created_at_index".to_string(), json!(created_at_index));
                self.error_result(
                    McpError::new(
                        McpErrorCode::InvalidArgument,
                        format!(
                            "Operation {index}: cannot {verb} {entity} {id} — updating or \
                             deleting a {entity} created in the same batch (operation \
                             {created_at_index}) is not supported in v1. Commit the creation \
                             first, then {verb} it in a follow-up call. The whole batch was \
                             rolled back."
                        ),
                    )
                    .details(serde_json::Value::Object(details)),
                )
            }
        }
    }

    /// Classify a database error per #3234, augmented with the batch's
    /// `failed_op_index`. Mirrors `db_error`'s unique-violation enrichment
    /// (structured details plus legacy top-level fields).
    fn batch_db_error(&self, index: Option<usize>, e: &Error) -> ToolError {
        // `with_detail` MERGES (rather than replaces), so any structured details
        // the classifier already attached survive — e.g. a configurable
        // interner-cap `CapacityExceeded` keeps its `{resource, current, limit}`
        // (Issue #3723), byte-identical to the create_node/HTTP envelope, with
        // the batch's `failed_op_index` added alongside.
        let mut err = McpError::from_db_error(e).with_detail("failed_op_index", json!(index));
        let mut top_level = serde_json::Map::new();

        if let Some(crate::core::error::ConstraintError::UniqueViolation {
            label,
            property,
            value,
            existing_node_id,
        }) = e.as_constraint()
        {
            err = err
                .with_detail("label", json!(label))
                .with_detail("property", json!(property))
                .with_detail("value", json!(value))
                .with_detail("existing_node_id", json!(existing_node_id.as_u64()));
            top_level.insert("success".to_string(), json!(false));
            top_level.insert("constraint_violation".to_string(), json!(true));
            top_level.insert("label".to_string(), json!(label));
            top_level.insert("property".to_string(), json!(property));
            top_level.insert("value".to_string(), json!(value));
            top_level.insert(
                "existing_node_id".to_string(),
                json!(existing_node_id.as_u64()),
            );
        }

        Self::error_result_with_top_level(err, top_level)
    }
}

// ============================================================================
// Phase 1 — per-op validation
// ============================================================================

/// Phase-1 state: the ops, their aliases, and what earlier ops write.
struct BatchPlanner<'a> {
    server: &'a AletheiaMcpServer,
    ops: &'a [BatchOperation],
    aliases: HashMap<&'a str, usize>,
    /// Committed node id -> (op index, detach) of the op that deletes it.
    deleted_nodes: HashMap<u64, (usize, bool)>,
    /// Committed id -> index of the op that writes it. A batch writes a
    /// committed entity at most once.
    written_nodes: HashMap<u64, usize>,
    written_edges: HashMap<u64, usize>,
}

impl<'a> BatchPlanner<'a> {
    fn new(
        server: &'a AletheiaMcpServer,
        ops: &'a [BatchOperation],
        aliases: HashMap<&'a str, usize>,
    ) -> Self {
        Self {
            server,
            ops,
            aliases,
            deleted_nodes: HashMap::new(),
            written_nodes: HashMap::new(),
            written_edges: HashMap::new(),
        }
    }

    /// Validate the op at `index`. Resolves refs, parses timestamps,
    /// properties, and provenance, and applies the v1 scope rules.
    ///
    /// Struct fields are evaluated in source order, so the first error is
    /// the same as in a check-by-check sequence.
    fn plan(&mut self, index: usize, op: &BatchOperation) -> PlanResult<PlannedOp> {
        Ok(match op {
            BatchOperation::CreateNode {
                label,
                properties,
                valid_time,
                provenance,
                alias,
            } => PlannedOp::CreateNode {
                label: label.clone(),
                fields: self.fields(index, properties.as_ref(), valid_time, provenance)?,
                alias: alias.clone(),
            },
            BatchOperation::CreateEdge {
                source_id,
                target_id,
                label,
                properties,
                valid_time,
                provenance,
            } => PlannedOp::CreateEdge {
                source: self.resolve(index, source_id)?,
                target: self.resolve(index, target_id)?,
                label: label.clone(),
                fields: self.fields(index, properties.as_ref(), valid_time, provenance)?,
                // Set by `mark_annihilated_edges`, when all deletes are known.
                annihilated_by: None,
            },
            BatchOperation::UpdateNode {
                node_id,
                properties,
                valid_time,
                provenance,
            } => PlannedOp::UpdateNode {
                node_id: self.committed_node(index, node_id, "update")?,
                fields: self.fields(index, Some(properties), valid_time, provenance)?,
            },
            BatchOperation::UpdateEdge {
                edge_id,
                properties,
                valid_time,
                provenance,
            } => PlannedOp::UpdateEdge {
                edge_id: self.committed_edge(index, *edge_id)?,
                fields: self.fields(index, Some(properties), valid_time, provenance)?,
            },
            BatchOperation::DeleteNode {
                node_id,
                detach,
                valid_time,
            } => self.plan_delete_node(index, node_id, detach.unwrap_or(false), valid_time)?,
            BatchOperation::DeleteEdge {
                edge_id,
                valid_time,
            } => PlannedOp::DeleteEdge {
                edge_id: self.committed_edge(index, *edge_id)?,
                valid_from: self.server.batch_valid_time(index, valid_time)?,
            },
            // Committed node id only, one write per committed entity: the
            // same rules as update and delete.
            BatchOperation::CompareAndSetNode {
                node_id,
                expected_version,
                properties,
                valid_time,
                provenance,
            } => PlannedOp::CompareAndSetNode {
                node_id: self.committed_node(index, node_id, "compare-and-set")?,
                expected_version: self.expected_version(index, *expected_version)?,
                fields: self.fields(index, properties.as_ref(), valid_time, provenance)?,
            },
        })
    }

    /// Parse the properties, the valid time, and the provenance, in this
    /// order.
    fn fields(
        &self,
        index: usize,
        properties: Option<&HashMap<String, serde_json::Value>>,
        valid_time: &Option<String>,
        provenance: &Option<ProvenanceRequest>,
    ) -> PlanResult<WriteFields> {
        Ok(WriteFields {
            properties: self.server.batch_properties(index, properties)?,
            valid_from: self.server.batch_valid_time(index, valid_time)?,
            provenance: self.server.batch_provenance(index, provenance.clone())?,
        })
    }

    fn resolve(&self, index: usize, node_ref: &BatchNodeRef) -> PlanResult<ResolvedNode> {
        self.server.batch_resolve_ref(
            index,
            node_ref,
            &self.aliases,
            self.ops,
            &self.deleted_nodes,
        )
    }

    fn committed_node(
        &mut self,
        index: usize,
        node_ref: &BatchNodeRef,
        verb: &str,
    ) -> PlanResult<NodeId> {
        self.server
            .batch_committed_node(index, node_ref, verb, &mut self.written_nodes)
    }

    fn committed_edge(&mut self, index: usize, id: u64) -> PlanResult<EdgeId> {
        self.server
            .batch_committed_edge(index, id, &mut self.written_edges)
    }

    fn expected_version(
        &self,
        index: usize,
        version: u64,
    ) -> PlanResult<crate::core::id::VersionId> {
        crate::core::id::VersionId::new(version).map_err(|e| {
            self.server.batch_invalid(
                index,
                format!("Operation {index}: invalid expected_version: {e}"),
                serde_json::Map::new(),
            )
        })
    }

    /// Validate a `delete_node` op and record the delete for later ops.
    ///
    /// A cascade (`detach: true`) cannot be backdated, so `valid_time` with
    /// `detach: true` is rejected.
    fn plan_delete_node(
        &mut self,
        index: usize,
        node_ref: &BatchNodeRef,
        detach: bool,
        valid_time: &Option<String>,
    ) -> PlanResult<PlannedOp> {
        let valid_from = self.server.batch_valid_time(index, valid_time)?;
        if detach && valid_from.is_some() {
            return Err(self.server.batch_invalid(
                index,
                format!(
                    "Operation {index}: valid_time is not supported together with \
                     detach:true; cascade delete does not support backdating. Delete \
                     the connected edges individually with valid_time, or omit \
                     valid_time to cascade-delete at now."
                ),
                serde_json::Map::new(),
            ));
        }
        let node_id = self.committed_node(index, node_ref, "delete")?;
        self.deleted_nodes.insert(node_id.as_u64(), (index, detach));
        Ok(PlannedOp::DeleteNode {
            node_id,
            detach,
            valid_from,
        })
    }

    /// Annihilation pass, after all deletes are known.
    ///
    /// A batch-created edge whose committed endpoint a later `delete_node` +
    /// `detach: true` removes is elided from the transaction (module docs).
    /// The earliest such delete wins. An elided edge with an explicit
    /// valid_time is rejected: the elision would erase a backdated fact that
    /// single-op sequencing (create, commit, then delete) keeps in history.
    fn mark_annihilated_edges(&self, planned: &mut [PlannedOp]) -> PlanResult<()> {
        for (index, op) in planned.iter_mut().enumerate() {
            let PlannedOp::CreateEdge {
                source,
                target,
                fields,
                annihilated_by,
                ..
            } = op
            else {
                continue;
            };
            let Some(k) = first_detach_delete(index, [*source, *target], &self.deleted_nodes)
            else {
                continue;
            };
            if fields.valid_from.is_some() {
                let mut details = serde_json::Map::new();
                details.insert("removed_by_delete_at_index".to_string(), json!(k));
                return Err(self.server.batch_invalid(
                    index,
                    format!(
                        "Operation {index}: this create_edge carries an explicit valid_time, \
                         but operation {k} detach-deletes one of its endpoints later in the \
                         batch, which would elide the edge and silently erase the backdated \
                         fact. Drop the create_edge from this batch, or commit it in a \
                         separate call before the delete (single-op sequencing preserves the \
                         fact in history)."
                    ),
                    details,
                ));
            }
            *annihilated_by = Some(k);
        }
        Ok(())
    }
}

// ============================================================================
// Phase 2 — execution inside one write transaction
// ============================================================================

/// Phase-2 state: the transaction and the batch-local ledger.
struct BatchRun<'t> {
    tx: &'t mut crate::api::transaction::WriteTransaction,
    /// Real `NodeId` of each `create_node` op, by op index (local-ref target).
    created_nodes: Vec<Option<NodeId>>,
    /// Edges created in this batch, with resolved endpoints.
    /// `count_connected_edges` and `delete_node_cascade` see only committed
    /// storage, so the #3209 contract in a batch uses this ledger
    /// (Issue #3231).
    batch_edges: Vec<BatchEdge>,
    /// Committed edges deleted so far (explicitly or by cascade) -> op index.
    deleted_committed_edges: HashMap<u64, usize>,
    /// Committed edges updated so far -> (source, target, op index). A later
    /// cascade over one of them is refused: it would discard the update.
    updated_committed_edges: HashMap<u64, (NodeId, NodeId, usize)>,
    /// Ids of entities created in this batch -> op index. An update or
    /// delete of one of them is a guessed-id write to an uncommitted entity:
    /// the v1-scope rejection that `batch_committed_node` applies to the
    /// `$ref` spelling. Buffer-aware reads (Issue #3417) removed the
    /// `NOT_FOUND` that used to catch the integer-id form.
    created_node_ids: HashMap<u64, usize>,
    created_edge_ids: HashMap<u64, usize>,
    /// What each deletion records: the caller's principal. A delete op takes
    /// no provenance of its own, as in `run_delete_node`.
    deleted_by: Option<Provenance>,
    ref_map: serde_json::Map<String, serde_json::Value>,
}

impl<'t> BatchRun<'t> {
    fn new(
        tx: &'t mut crate::api::transaction::WriteTransaction,
        op_count: usize,
        deleted_by: Option<Provenance>,
    ) -> Self {
        Self {
            tx,
            created_nodes: vec![None; op_count],
            batch_edges: Vec::new(),
            deleted_committed_edges: HashMap::new(),
            updated_committed_edges: HashMap::new(),
            created_node_ids: HashMap::new(),
            created_edge_ids: HashMap::new(),
            deleted_by,
            ref_map: serde_json::Map::new(),
        }
    }

    /// Execute the planned ops in order.
    fn run(mut self, planned: &[PlannedOp]) -> Result<BatchOutput, BatchAbort> {
        let mut results = Vec::with_capacity(planned.len());
        for (index, op) in planned.iter().enumerate() {
            results.push(self.apply(index, op)?);
        }
        Ok((results, self.ref_map))
    }

    /// Execute the op at `index`. Returns its result object.
    fn apply(&mut self, index: usize, op: &PlannedOp) -> Result<serde_json::Value, BatchAbort> {
        match op {
            PlannedOp::CreateNode {
                label,
                fields,
                alias,
            } => self.create_node(index, label, fields, alias.as_deref()),
            PlannedOp::CreateEdge {
                source,
                target,
                label,
                fields,
                annihilated_by,
            } => {
                let source = resolve_local(index, *source, &self.created_nodes)?;
                let target = resolve_local(index, *target, &self.created_nodes)?;
                match annihilated_by {
                    Some(k) => Ok(self.elide_edge(index, source, target, *k)),
                    None => self.create_edge(index, source, target, label, fields),
                }
            }
            PlannedOp::UpdateNode { node_id, fields } => self.update_node(index, *node_id, fields),
            PlannedOp::UpdateEdge { edge_id, fields } => self.update_edge(index, *edge_id, fields),
            PlannedOp::DeleteNode {
                node_id,
                detach,
                valid_from,
            } => self.delete_node(index, *node_id, *detach, *valid_from),
            PlannedOp::DeleteEdge {
                edge_id,
                valid_from,
            } => self.delete_edge(index, *edge_id, *valid_from),
            PlannedOp::CompareAndSetNode {
                node_id,
                expected_version,
                fields,
            } => self.compare_and_set_node(index, *node_id, *expected_version, fields),
        }
    }

    fn create_node(
        &mut self,
        index: usize,
        label: &str,
        fields: &WriteFields,
        alias: Option<&str>,
    ) -> Result<serde_json::Value, BatchAbort> {
        let node_id = self
            .tx
            .create_node_with_options(label, fields.properties.clone(), fields.options())
            .map_err(op_err(index))?;
        let version_id = self.tx.buffered_node_version(node_id).map(|v| v.as_u64());
        self.created_nodes[index] = Some(node_id);
        self.created_node_ids.insert(node_id.as_u64(), index);
        if let Some(alias) = alias {
            self.ref_map
                .insert(alias.to_string(), json!(node_id.as_u64()));
        }
        Ok(json!({
            "op": "create_node",
            "index": index,
            "ref": alias,
            "node_id": node_id.as_u64(),
            "version_id": version_id
        }))
    }

    /// Record an elided edge: a later detach-delete of an endpoint removes
    /// it (module docs). The edge never goes to the transaction. The ledger
    /// keeps it for the edge counts.
    fn elide_edge(
        &mut self,
        index: usize,
        source: NodeId,
        target: NodeId,
        removed_at: usize,
    ) -> serde_json::Value {
        self.batch_edges.push(BatchEdge {
            source,
            target,
            annihilated_by: Some(removed_at),
        });
        json!({
            "op": "create_edge",
            "index": index,
            "edge_id": serde_json::Value::Null,
            "version_id": serde_json::Value::Null,
            "source_id": source.as_u64(),
            "target_id": target.as_u64(),
            "removed_by_delete_at_index": removed_at
        })
    }

    fn create_edge(
        &mut self,
        index: usize,
        source: NodeId,
        target: NodeId,
        label: &str,
        fields: &WriteFields,
    ) -> Result<serde_json::Value, BatchAbort> {
        let edge_id = self
            .tx
            .create_edge_with_options(
                source,
                target,
                label,
                fields.properties.clone(),
                fields.options(),
            )
            .map_err(op_err(index))?;
        let version_id = self.tx.buffered_edge_version(edge_id).map(|v| v.as_u64());
        self.created_edge_ids.insert(edge_id.as_u64(), index);
        self.batch_edges.push(BatchEdge {
            source,
            target,
            annihilated_by: None,
        });
        Ok(json!({
            "op": "create_edge",
            "index": index,
            "edge_id": edge_id.as_u64(),
            "version_id": version_id,
            "source_id": source.as_u64(),
            "target_id": target.as_u64()
        }))
    }

    fn update_node(
        &mut self,
        index: usize,
        node_id: NodeId,
        fields: &WriteFields,
    ) -> Result<serde_json::Value, BatchAbort> {
        self.check_not_created_node(index, node_id, "update")?;
        self.tx
            .update_node_with_options(node_id, fields.properties.clone(), fields.options())
            .map_err(op_err(index))?;
        let version_id = self.tx.buffered_node_version(node_id).map(|v| v.as_u64());
        Ok(json!({
            "op": "update_node",
            "index": index,
            "node_id": node_id.as_u64(),
            "version_id": version_id
        }))
    }

    fn update_edge(
        &mut self,
        index: usize,
        edge_id: EdgeId,
        fields: &WriteFields,
    ) -> Result<serde_json::Value, BatchAbort> {
        self.check_not_created_edge(index, edge_id, "update")?;
        self.check_not_cascaded(index, edge_id)?;
        // Keep the endpoints: a later detach-delete of an endpoint is then
        // refused, and does not discard this update.
        let edge = self.tx.get_edge(edge_id).map_err(op_err(index))?;
        self.tx
            .update_edge_with_options(edge_id, fields.properties.clone(), fields.options())
            .map_err(op_err(index))?;
        let version_id = self.tx.buffered_edge_version(edge_id).map(|v| v.as_u64());
        self.updated_committed_edges
            .insert(edge_id.as_u64(), (edge.source, edge.target, index));
        Ok(json!({
            "op": "update_edge",
            "index": index,
            "edge_id": edge_id.as_u64(),
            "version_id": version_id
        }))
    }

    /// The core write options for a deletion.
    fn delete_options(&self, valid_from: Option<Timestamp>) -> WriteRequestOptions {
        write_options(valid_from, self.deleted_by.clone())
    }

    /// Execute a `delete_node` op under the #3209 safe-by-default contract,
    /// counted against committed **and** batch-created adjacency.
    fn delete_node(
        &mut self,
        index: usize,
        node_id: NodeId,
        detach: bool,
        valid_from: Option<Timestamp>,
    ) -> Result<serde_json::Value, BatchAbort> {
        self.check_not_created_node(index, node_id, "delete")?;
        // Existence check through the transaction (the same snapshot as the
        // delete), so a missing node reports NOT_FOUND at this index.
        self.tx.get_node(node_id).map_err(op_err(index))?;
        let live_committed = self.live_committed_edges(index, node_id)?;
        // Batch-created edges still alive at this op. The ledger has one
        // entry for each edge, so a batch self-loop counts once.
        let live_batch = self
            .batch_edges
            .iter()
            .filter(|e| e.touches(node_id) && e.alive_at(index))
            .count();
        let connected_edges = live_committed.len() + live_batch;
        let edges_removed = if detach {
            self.cascade_delete(index, node_id, &live_committed)?
        } else if connected_edges > 0 {
            // Refuse by default: never orphan an edge.
            return Err(BatchAbort::Refused {
                index,
                node_id: node_id.as_u64(),
                connected_edges,
            });
        } else {
            self.tx
                .delete_node_with_options(node_id, self.delete_options(valid_from))
                .map_err(op_err(index))?;
            0
        };
        Ok(json!({
            "op": "delete_node",
            "index": index,
            "node_id": node_id.as_u64(),
            "detached": detach,
            "edges_removed": edges_removed
        }))
    }

    /// The distinct committed edges of `node_id` that this batch has not
    /// deleted. A self-loop is in both directions but is one edge, as in the
    /// `retract_node` count.
    fn live_committed_edges(
        &self,
        index: usize,
        node_id: NodeId,
    ) -> Result<Vec<EdgeId>, BatchAbort> {
        let mut edges = self.tx.get_outgoing_edges(node_id).map_err(op_err(index))?;
        edges.extend(self.tx.get_incoming_edges(node_id).map_err(op_err(index))?);
        edges.sort_unstable();
        edges.dedup();
        edges.retain(|e| !self.deleted_committed_edges.contains_key(&e.as_u64()));
        Ok(edges)
    }

    /// Detach-delete `node_id`. Returns the number of edges removed: the
    /// committed edges deleted now, plus the batch-created edges this op
    /// elides.
    fn cascade_delete(
        &mut self,
        index: usize,
        node_id: NodeId,
        live_committed: &[EdgeId],
    ) -> Result<usize, BatchAbort> {
        // If the cascade would discard an edge update made earlier in this
        // batch, refuse and name the earliest update.
        if let Some((edge_id, updated_at_index)) = earliest_updated_edge(
            node_id,
            &self.updated_committed_edges,
            &self.deleted_committed_edges,
        ) {
            return Err(BatchAbort::UpdatedEdgeCascade {
                index,
                edge_id,
                node_id: node_id.as_u64(),
                updated_at_index,
            });
        }
        // Do not use `delete_node_cascade`: it reads committed adjacency
        // again and would delete edges that this batch already removed.
        for edge_id in live_committed {
            self.tx
                .delete_edge_with_options(*edge_id, self.delete_options(None))
                .map_err(op_err(index))?;
            self.deleted_committed_edges.insert(edge_id.as_u64(), index);
        }
        self.tx
            .delete_node_with_options(node_id, self.delete_options(None))
            .map_err(op_err(index))?;
        let elided = self
            .batch_edges
            .iter()
            .filter(|e| e.touches(node_id) && e.annihilated_by == Some(index))
            .count();
        Ok(live_committed.len() + elided)
    }

    fn delete_edge(
        &mut self,
        index: usize,
        edge_id: EdgeId,
        valid_from: Option<Timestamp>,
    ) -> Result<serde_json::Value, BatchAbort> {
        self.check_not_created_edge(index, edge_id, "delete")?;
        self.check_not_cascaded(index, edge_id)?;
        self.tx
            .delete_edge_with_options(edge_id, self.delete_options(valid_from))
            .map_err(op_err(index))?;
        self.deleted_committed_edges.insert(edge_id.as_u64(), index);
        Ok(json!({
            "op": "delete_edge",
            "index": index,
            "edge_id": edge_id.as_u64()
        }))
    }

    /// A `CasMismatch` aborts the whole batch through `BatchAbort::Op`
    /// (`FAILED_PRECONDITION`).
    fn compare_and_set_node(
        &mut self,
        index: usize,
        node_id: NodeId,
        expected_version: crate::core::id::VersionId,
        fields: &WriteFields,
    ) -> Result<serde_json::Value, BatchAbort> {
        self.check_not_created_node(index, node_id, "compare-and-set")?;
        let version_id = self
            .tx
            .compare_and_set_node_with_options(
                node_id,
                expected_version,
                fields.properties.clone(),
                fields.options(),
            )
            .map_err(op_err(index))?;
        Ok(json!({
            "op": "compare_and_set_node",
            "index": index,
            "node_id": node_id.as_u64(),
            "version_id": version_id.as_u64()
        }))
    }

    /// Reject a write to a node that this batch created (see
    /// `created_node_ids`).
    fn check_not_created_node(
        &self,
        index: usize,
        node_id: NodeId,
        verb: &'static str,
    ) -> Result<(), BatchAbort> {
        reject_batch_created(
            index,
            &self.created_node_ids,
            "node",
            node_id.as_u64(),
            verb,
        )
    }

    /// Reject a write to an edge that this batch created.
    fn check_not_created_edge(
        &self,
        index: usize,
        edge_id: EdgeId,
        verb: &'static str,
    ) -> Result<(), BatchAbort> {
        reject_batch_created(
            index,
            &self.created_edge_ids,
            "edge",
            edge_id.as_u64(),
            verb,
        )
    }

    /// Reject a write to a committed edge that an earlier cascade removed.
    fn check_not_cascaded(&self, index: usize, edge_id: EdgeId) -> Result<(), BatchAbort> {
        match self.deleted_committed_edges.get(&edge_id.as_u64()) {
            Some(&removed_at_index) => Err(BatchAbort::EdgeRemovedByCascade {
                index,
                edge_id: edge_id.as_u64(),
                removed_at_index,
            }),
            None => Ok(()),
        }
    }
}

// ============================================================================
// Free helpers
// ============================================================================

/// Build the core write options from a planned op's valid_time/provenance.
fn write_options(
    valid_from: Option<Timestamp>,
    provenance: Option<Provenance>,
) -> WriteRequestOptions {
    let mut options = WriteRequestOptions::new();
    if let Some(valid_from) = valid_from {
        options = options.with_valid_from(valid_from);
    }
    if let Some(provenance) = provenance {
        options = options.with_provenance(provenance);
    }
    options
}

/// Turn a statically resolved endpoint into a real `NodeId` at execution
/// time. A `Local` target always names an earlier, already-executed
/// `create_node` op (pre-validation guarantees it); a missing id here is an
/// internal invariant breach, reported as such rather than panicking.
fn resolve_local(
    index: usize,
    resolved: ResolvedNode,
    created_nodes: &[Option<NodeId>],
) -> Result<NodeId, BatchAbort> {
    match resolved {
        ResolvedNode::Committed(id) => Ok(id),
        ResolvedNode::Local(defined_at) => created_nodes
            .get(defined_at)
            .copied()
            .flatten()
            .ok_or_else(|| BatchAbort::Internal {
                index,
                message: format!(
                    "internal invariant breach: local ref target (op {defined_at}) has no \
                     allocated node id"
                ),
            }),
    }
}

/// Map a database error to the abort for the op at `index`.
fn op_err(index: usize) -> impl Fn(Error) -> BatchAbort {
    move |source| BatchAbort::Op { index, source }
}

/// Reject a write to the entity `id` if this batch created it.
fn reject_batch_created(
    index: usize,
    created: &HashMap<u64, usize>,
    entity: &'static str,
    id: u64,
    verb: &'static str,
) -> Result<(), BatchAbort> {
    match created.get(&id) {
        Some(&created_at_index) => Err(BatchAbort::BatchCreatedRefWrite {
            index,
            entity,
            id,
            created_at_index,
            verb,
        }),
        None => Ok(()),
    }
}

/// The rule that a `ref` alias breaks, if any. Duplicates are checked
/// separately.
fn alias_rule_violation(index: usize, alias: &str) -> Option<String> {
    if alias.is_empty() {
        return Some(format!("Operation {index}: `ref` must not be empty"));
    }
    if alias.starts_with('$') {
        return Some(format!(
            "Operation {index}: `ref` \"{alias}\" must not start with '$' \
             (the '$' prefix is used when referencing, not when defining)"
        ));
    }
    if alias.chars().all(|c| c.is_ascii_digit()) {
        return Some(format!(
            "Operation {index}: `ref` \"{alias}\" must not be purely numeric; \
             numeric references are reserved for positional '$<index>' refs"
        ));
    }
    None
}

/// The earliest op after `index` that detach-deletes a committed endpoint.
fn first_detach_delete(
    index: usize,
    endpoints: [ResolvedNode; 2],
    deleted_nodes: &HashMap<u64, (usize, bool)>,
) -> Option<usize> {
    endpoints
        .iter()
        .filter_map(|endpoint| match endpoint {
            ResolvedNode::Committed(node_id) => deleted_nodes.get(&node_id.as_u64()),
            ResolvedNode::Local(_) => None,
        })
        .filter(|&&(k, detach)| detach && k > index)
        .map(|&(k, _)| k)
        .min()
}

/// The earliest update in this batch of a live committed edge of `node_id`,
/// as `(edge_id, updated_at_index)`. The minimum index makes the result
/// independent of the `HashMap` order.
fn earliest_updated_edge(
    node_id: NodeId,
    updated: &HashMap<u64, (NodeId, NodeId, usize)>,
    deleted: &HashMap<u64, usize>,
) -> Option<(u64, usize)> {
    updated
        .iter()
        .filter(|(edge_id, (source, target, _))| {
            (*source == node_id || *target == node_id) && !deleted.contains_key(*edge_id)
        })
        .map(|(edge_id, (_, _, updated_at))| (*edge_id, *updated_at))
        .min_by_key(|&(_, updated_at)| updated_at)
}

#[cfg(test)]
mod tests;
