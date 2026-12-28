//! AletheiaDB MCP Server implementation.
//!
//! This module implements the [Model Context Protocol (MCP)](https://modelcontextprotocol.io/) server
//! for AletheiaDB, enabling Large Language Models (LLMs) to interact with the database.
//!
//! # Overview
//!
//! The MCP server exposes AletheiaDB's capabilities as a set of "tools" that an LLM can invoke.
//! This allows AI agents to:
//! - **Query Knowledge**: Retrieve nodes, edges, and their properties.
//! - **Modify Graph**: Create, update, and delete nodes and edges.
//! - **Semantic Search**: Find similar nodes using vector embeddings.
//! - **Time Travel**: Query the graph as it existed at any point in history.
//! - **Hybrid Search**: Combine graph traversal, vector search, and temporal filtering.
//!
//! # Available Tools
//!
//! The server exposes over 20 tools, categorized by function:
//!
//! | Category | Key Tools | Description |
//! |----------|-----------|-------------|
//! | **Nodes** | `get_node`, `create_node`, `update_node` | CRUD operations for nodes |
//! | **Edges** | `get_edge`, `create_edge`, `traverse` | CRUD and traversal for edges |
//! | **Vector** | `find_similar`, `enable_vector_index` | Semantic similarity search |
//! | **Temporal** | `get_node_at_time`, `find_nodes_at_time`, `get_node_history`, `temporal_extent` | Time-travel queries, history, and dataset extent |
//! | **Hybrid** | `hybrid_query` | Combined graph + vector + temporal queries |
//! | **Schema** | `get_schema` | Discover node labels, edge types, and property keys (optionally bi-temporal) |
//!
//! # Examples
//!
//! Below are examples of how to interact with the key tools using JSON-RPC requests (the underlying protocol of MCP).
//!
//! ## 1. Creating a Node
//!
//! **Request:** `create_node`
//! ```json
//! {
//!   "label": "Person",
//!   "properties": {
//!     "name": "Alice",
//!     "age": 30,
//!     "interests": ["Rust", "Graphs"]
//!   }
//! }
//! ```
//!
//! **Response:**
//! ```json
//! {
//!   "id": 1,
//!   "label": "Person",
//!   "properties": {
//!     "name": "Alice",
//!     "age": 30,
//!     "interests": ["Rust", "Graphs"]
//!   }
//! }
//! ```
//!
//! ## 2. Vector Search
//!
//! **Request:** `find_similar`
//! ```json
//! {
//!   "property_name": "embedding",
//!   "embedding": [0.1, 0.2, 0.3, ...],
//!   "k": 5
//! }
//! ```
//!
//! **Response:**
//! ```json
//! {
//!   "results": [
//!     {
//!       "node": {
//!         "id": 42,
//!         "label": "Document",
//!         "properties": { "title": "Rust Guide", ... }
//!       },
//!       "score": 0.98
//!     },
//!     ...
//!   ],
//!   "count": 5
//! }
//! ```
//!
//! ## 3. Hybrid Query (Graph + Vector + Time)
//!
//! **Request:** `hybrid_query`
//! ```json
//! {
//!   "start_node_id": 1,
//!   "traverse_edge": "KNOWS",
//!   "query_embedding": [0.1, 0.2, ...],
//!   "valid_time": "2024-01-01T00:00:00Z"
//! }
//! ```
//!
//! # Usage
//!
//! The server is typically run as a standalone binary communicating over stdio:
//!
//! ```bash
//! cargo run --bin aletheia-mcp --features mcp-server
//! ```
//!
//! Or embedded within a larger application:
//!
//! ```rust,ignore
//! use std::sync::Arc;
//! use aletheiadb::AletheiaDB;
//! use aletheiadb::mcp::AletheiaMcpServer;
//! // Requires 'rmcp' dependency
//! use rmcp::{ServiceExt, transport::stdio};
//!
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let db = Arc::new(AletheiaDB::new()?);
//! let server = AletheiaMcpServer::new(db);
//!
//! // Run the server over stdio (blocks until stdin closes)
//! let service = server.serve(stdio()).await?;
//! service.waiting().await?;
//! # Ok(())
//! # }
//! ```

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use base64::Engine;
use chrono::{DateTime, Utc};
use rmcp::{
    ErrorData as RmcpErrorData, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities, ServerConfig,
        Tool,
    },
    service::{RequestContext, RoleServer},
};
use serde_json::json;

use crate::api::transaction::WriteOps;
use crate::core::changefeed::ChangeCursor;
use crate::core::changefeed_subscription::{ChangeFilter, RecvError, Subscription};
use crate::core::namespace::namespace_of;
use crate::core::property::json::{json_to_property_map, json_to_property_value};
use crate::core::temporal::{TIMESTAMP_MAX, time};
use crate::core::{
    ChangeFeedQuery, ChangeType, EdgeId, GLOBAL_INTERNER, NodeId, PropertyMap, PropertyValue,
    Provenance, ProvenanceFilter, Timestamp, VersionId,
};
use crate::db::AletheiaDB;
use crate::index::vector::{DistanceMetric, HnswConfig};
use crate::query::builder::Query;
use crate::query::executor::EntityResult;
use crate::query::ir::{QueryOp, TraversalDepth};
use crate::query::limits::QueryResourceLimits;
use crate::query::metric::exact_metric;
use crate::query::plan::{QueryHints, TemporalContext};
use crate::storage::historical::NO_END;

use super::as_of_guard;
use super::at_time_hint::{self, EntityKind, RequestedTime};
use super::auth::{McpAuthConfig, SessionAuth, read_only_replica_error, tool_access_class};
use super::batch::ApplyBatchRequest;
use super::budget;
use super::cursor::{CursorManager, CursorPayload};
use super::error::{McpError, McpErrorCode, query_kind_classification};
use super::limits::{
    EffectiveQueryLimits, LimitCounters, LimitCountsSnapshot, LimitDimension, QueryLimitsConfig,
};
use super::page::{ChangeRow, PageBody, ScopedTraversalResult, VersionRow};
use super::read_point::{ReadPoint, ReadPoints};
use super::resume::{CursorRows, PagePositions, PageRows, PageSource};
use super::tool_error::{ToolError, ToolResult, ToolResultExt};
use super::tools::*;
use super::unknown_argument;
use super::version_id_hint;
use crate::auth::{AccessClass, AuthMode, Principal};
use query_cursor::QueryScan;
use query_rows::{QueryRows, print_within};
use worker_pool::{Job, WorkerPool};

mod parallel_cursor;
mod query_cursor;
mod query_rows;
mod worker_pool;

/// The entity a point-in-time read asked for (see `at_time_error`).
#[derive(Debug, Clone, Copy)]
enum AtTimeTarget {
    Node(NodeId),
    Edge(EdgeId),
}

// ============================================================================
// Resource Limits (to prevent DoS attacks)
// ============================================================================

/// Maximum traversal depth to prevent stack overflow and excessive computation.
/// Increased from 10 to 20 to support business scenarios:
/// - Social network analysis (6 degrees of separation)
/// - Supply chain tracking (can exceed 10 hops)
/// - Genealogy and multi-generation queries
///
///   Still provides DoS protection via query timeouts and result limits.
const MAX_TRAVERSAL_DEPTH: usize = 20;

/// Maximum number of results to return in a single query.
const MAX_RESULT_LIMIT: usize = 10_000;

/// Default number of results to return.
const DEFAULT_RESULT_LIMIT: usize = 100;

/// Maximum pagination offset to prevent excessive memory usage.
/// Since we fetch limit+offset rows and then skip, this limits total rows fetched.
const MAX_PAGINATION_OFFSET: usize = 10_000;

/// Maximum k for vector similarity search.
const MAX_VECTOR_K: usize = 1000;

/// Node-expansion budget per unit of `max_depth` for the `semantic_path` tool
/// (Issue #2907). The unbounded A* search is a DoS risk on large/adversarial
/// graphs when the endpoints are attacker-controlled; the MCP surface therefore
/// derives a bounded expansion budget (`max_depth * this`, both clamped) and
/// aborts the search once it is exhausted.
#[cfg(feature = "semantic-search")]
const SEMANTIC_PATH_EXPANSIONS_PER_DEPTH: usize = 1_000;

/// Default k for vector similarity search.
const DEFAULT_VECTOR_K: usize = 10;

/// Default transaction time placeholder string.
const TRANSACTION_TIME_NOW: &str = "now";

/// Maximum UTF-8 byte length of a single text input accepted by the embedding
/// tools (Issue #2906). Bounds per-request embedding work and memory so an
/// oversized input is rejected with `INVALID_ARGUMENT` before any model runs.
///
/// Only referenced by the feature-on embedding handlers; gated so the
/// feature-off build (whose handlers return the unavailable-feature error
/// without validating) does not carry a dead constant.
#[cfg(feature = "embeddings")]
const MAX_EMBED_TEXT_BYTES: usize = 64 * 1024;

/// Maximum number of text strings accepted by `embed_text` in one call
/// (Issue #2906).
#[cfg(feature = "embeddings")]
const MAX_EMBED_TEXTS: usize = 256;

/// Maximum number of per-chunk embeddings `embed_text` returns in one call
/// (Issue #2906). Also the ceiling `max_chunks` is clamped to.
#[cfg(feature = "embeddings")]
const MAX_EMBED_CHUNKS: usize = 512;

/// Character window size used to chunk-expand each `embed_text` input document
/// before embedding (Issue #2906). A long document is split into contiguous
/// windows of at most this many Unicode scalar values, so it yields MULTIPLE
/// aligned embeddings instead of being silently truncated to a single vector.
/// Matches `embed_anything`'s default document chunk size.
#[cfg(feature = "embeddings")]
const EMBED_CHUNK_SIZE_CHARS: usize = 1000;

/// Split `text` into contiguous character windows of at most `chunk_size_chars`
/// Unicode scalar values each (Issue #2906 chunk expansion).
///
/// A deterministic, model-independent splitter so a long `embed_text` input
/// document expands into MULTIPLE chunks (each subsequently embedded and
/// aligned to its own [`EmbedData`](crate::embeddings::EmbedData)) rather than
/// being silently truncated to a single vector. Splits on Unicode scalar
/// boundaries, so every chunk is valid UTF-8. Empty input yields a single empty
/// chunk (callers validate non-empty input upstream). `chunk_size_chars` must
/// be non-zero.
#[cfg(feature = "embeddings")]
pub(crate) fn split_text_into_chunks(text: &str, chunk_size_chars: usize) -> Vec<String> {
    debug_assert!(chunk_size_chars > 0, "chunk size must be non-zero");
    let chunk_size_chars = chunk_size_chars.max(1);
    if text.is_empty() {
        return vec![String::new()];
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut count = 0usize;
    for ch in text.chars() {
        current.push(ch);
        count += 1;
        if count == chunk_size_chars {
            chunks.push(std::mem::take(&mut current));
            count = 0;
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Default maximum number of operations accepted by a single `apply_batch`
/// call (Issue #3231). Deliberately far below the core transaction buffer's
/// own DoS cap (`WriteBuffer::DEFAULT_MAX_OPERATIONS` = 50,000), so the MCP
/// surface bound is always the one that fires, with the limit echoed in the
/// rejection per the #3226 completeness convention.
pub(crate) const DEFAULT_MAX_BATCH_OPERATIONS: usize = 1000;

/// Default maximum number of designation targets accepted by a single
/// `designate_subject` call (Issue #3701 hardening). Mirrors the `apply_batch`
/// cap: an over-cap request is rejected up front with `INVALID_ARGUMENT`
/// (limit echoed per the #3226 convention) before any registry mutation, so an
/// unbounded `targets` array cannot be used as a DoS vector. Configurable per
/// server via [`AletheiaMcpServer::with_max_designate_targets`].
pub(crate) const DEFAULT_MAX_DESIGNATE_TARGETS: usize = 1000;

/// AletheiaDB MCP Server.
///
/// Exposes AletheiaDB's graph, vector, and temporal capabilities through the Model Context Protocol.
/// This struct implements `rmcp::ServerHandler` to handle tool calls from an MCP client (typically an LLM).
///
/// # Resource Limits
///
/// To prevent Denial of Service (DoS) attacks and excessive resource usage, the server enforces several limits:
/// - **Max Traversal Depth**: 20 hops (prevents infinite loops and stack overflows)
/// - **Max Results**: 10,000 items (prevents OOM on large result sets)
/// - **Max Vector K**: 1,000 nearest neighbors (limits expensive similarity calculations)
///
/// # Thread Safety
///
/// The server is thread-safe and can handle concurrent requests. It holds an `Arc` to the underlying
/// database instance, which handles its own concurrency control via MVCC and lock-free structures.
#[derive(Clone)]
pub struct AletheiaMcpServer {
    db: Arc<AletheiaDB>,
    /// Maximum operations accepted by one `apply_batch` call (Issue #3231).
    pub(crate) max_batch_operations: usize,
    /// Maximum number of designation targets accepted by one
    /// `designate_subject` call (Issue #3701 hardening). An over-cap request is
    /// rejected up front with `INVALID_ARGUMENT` before any registry mutation.
    pub(crate) max_designate_targets: usize,
    /// Maximum number of entries accepted in a `priority_properties` budget
    /// array (Issue #3583). Bounds the one-time cost of building the protected-
    /// key set; an over-cap array is rejected with `INVALID_ARGUMENT`.
    pub(crate) max_priority_properties: usize,
    auth: SessionAuth,
    /// Snapshot-anchored keyset continuation cursors (Issue #3360). Shared
    /// (one manager == one MCP connection) so its live-cursor cap is a
    /// per-connection cap.
    cursors: Arc<CursorManager>,
    /// Per-query resource limits for the `query` tool (Issue #3368): wall-clock
    /// timeout, result-row cap, and result-byte cap, each with a server default,
    /// an operator ceiling, and a per-call override.
    query_limits: Arc<QueryLimitsConfig>,
    /// Per-dimension counters of over-limit terminations (Issue #3368
    /// observability). Shared so a cloned server (used for the timeout
    /// thread-race) increments the same counters.
    limit_counters: Arc<LimitCounters>,
    /// Number of `query` calls currently occupying a timeout-race worker
    /// thread (Issue #3368 DoS guard). Bounded by
    /// [`QueryLimitsConfig::max_in_flight_queries`]; a worker holds its slot
    /// for its whole (non-cancellable) lifetime — even after the caller has
    /// timed out and discarded it — so a still-running discarded query keeps
    /// occupying capacity. Shared across clones so the cloned server used for
    /// the race sees the same live count.
    in_flight_queries: Arc<AtomicUsize>,
    /// Reusable worker threads for the timeout race (Issue #4104). Shared
    /// across clones, like the in-flight count that bounds it.
    workers: Arc<WorkerPool>,
    /// Optional embedding-model handle (Issue #2906). Present only when the
    /// `embeddings` feature is compiled AND a model has been configured via
    /// [`with_embedder`](Self::with_embedder). `None` -> the embedding tools
    /// (`embed_query`, `embed_text`, `semantic_search`,
    /// `create_node_with_embedding`, `update_node_embedding`) return
    /// `FAILED_PRECONDITION` ("no embedding model configured"). The tools are
    /// advertised unconditionally (Design A); when the feature is *not*
    /// compiled they return a structured unavailable-feature error instead.
    #[cfg(feature = "embeddings")]
    embedder: Option<Arc<crate::embeddings::Embedder>>,
}

/// Outcome of the `await_changes` synchronous prelude (Issue #3673): either an
/// immediate result (bad args / subscribe error / catch-up hit) or a live
/// [`Subscription`] to wait on for `timeout`. Shared by the sync
/// [`AletheiaMcpServer::handle_await_changes`] (blocking Condvar) and the async
/// [`AletheiaMcpServer::dispatch_await_changes_async`] (event-driven Notify) so
/// both run identical subscribe + catch-up logic and differ only in HOW they
/// wait. The `Immediate` result is boxed so the enum's variants stay
/// size-balanced (`CallToolResult` is far larger than a `Subscription`).
/// The `hybrid_query` filters parsed from the raw arguments before the typed
/// request: the namespace scope, the provenance filter and (with
/// `semantic-retrieval-fusion`) the fusion policy.
struct HybridFilters {
    scope: crate::core::namespace::NamespaceScope,
    prov_filter: Option<ProvenanceFilter>,
    #[cfg(feature = "semantic-retrieval-fusion")]
    fusion_policy: Option<crate::db::fusion::FusionPolicy>,
}

/// Per-request state shared by the `hybrid_query` paths.
struct HybridContext {
    filters: HybridFilters,
    include_vectors: bool,
    now: Timestamp,
    /// The `(valid, transaction)` time the request reads at, or `None` for the
    /// current state. A request with one time reads the other at `now`.
    as_of: Option<(Timestamp, Timestamp)>,
}

impl HybridContext {
    fn passes_provenance(&self, node: &NodeResponse) -> bool {
        self.filters
            .prov_filter
            .as_ref()
            .is_none_or(|f| f.matches(node.provenance.as_ref()))
    }
}

/// The vector part of a `hybrid_query`.
struct HybridRanking {
    embedding: Arc<[f32]>,
    property: String,
    index_metric: DistanceMetric,
    /// The number of rows the caller asked for (`top_k`).
    k: usize,
    /// The number of rows to rank before the filters and the fusion that run
    /// on ranked rows. At least `k`.
    fetch: usize,
}

enum AwaitChangesStep {
    Immediate(Box<CallToolResult>),
    Block {
        sub: Subscription,
        timeout: std::time::Duration,
    },
}

/// RAII slot in the bounded in-flight-query pool (Issue #3368). Decrements the
/// shared counter on drop — which happens on the worker thread
/// when the WORKER finishes (never when the caller merely times out), so a
/// discarded-but-still-running query keeps holding its slot until it actually
/// completes.
struct InFlightGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Outcome of racing a query computation against its wall-clock deadline
/// (Issue #3368). Distinguishes a real timeout (retriable `RESOURCE_EXHAUSTED`)
/// from a worker that died — e.g. panicked — mid-computation (non-retriable
/// `INTERNAL`), so a deterministic panic is never mislabeled as an invisible,
/// infinitely-retriable timeout.
enum RaceOutcome {
    /// The worker finished within the deadline; carries its result.
    Completed(CallToolResult),
    /// The deadline elapsed before the worker finished.
    TimedOut,
    /// The worker's sender was dropped without a result (it panicked or was
    /// otherwise torn down) before the deadline.
    WorkerDied,
}

/// Where one snapshot-anchored cursor page (Issue #3360) starts and what it
/// pins: shared by the node keyset scans, the adjacency scans and traverse.
struct CursorPage<'a> {
    /// The tool the continuation cursor is bound to.
    tool: &'a str,
    /// The pinned `(valid, transaction)` coordinate every page answers at.
    snapshot: (Timestamp, Timestamp),
    /// Keyset position: the last id the previous pages are done with. That is
    /// the last id they emitted, or the last candidate they read when a page
    /// stopped at the candidate cap.
    after: Option<u64>,
    /// The id the scan ends before, for a parallel cursor.
    until: Option<u64>,
    /// `total_matching` and `sampled` of the first page, which counted the
    /// whole scan. The snapshot is fixed, so they hold for every page.
    total: Option<(usize, bool)>,
    limit: usize,
    include_vectors: bool,
    /// The cursor id of the page being resumed (empty on the first page), so
    /// the whole scan stays on one registry slot.
    parent_cid: String,
}

impl<'a> CursorPage<'a> {
    /// The first page of a cursored scan, pinned at `snapshot`.
    fn first(tool: &'a str, args: &serde_json::Value, snapshot: (Timestamp, Timestamp)) -> Self {
        Self {
            tool,
            snapshot,
            after: None,
            until: None,
            total: None,
            limit: AletheiaMcpServer::arg_limit(args),
            include_vectors: AletheiaMcpServer::arg_include_vectors(args),
            parent_cid: String::new(),
        }
    }

    /// The lowest id this page can return.
    fn first_id(&self) -> u64 {
        self.after.map_or(0, |after| after.saturating_add(1))
    }

    /// The ids this page can return.
    fn ids(&self) -> std::ops::Range<u64> {
        self.first_id()..self.until.unwrap_or(NO_END)
    }

    /// How many matches this page looks for. The first page counts them all.
    /// A later page looks for one more than it returns, to know whether it is
    /// the last one.
    fn wanted(&self) -> usize {
        match self.total {
            None => usize::MAX,
            Some(_) => self.limit.saturating_add(1),
        }
    }
}

/// What a `traverse` DFS walks: its start, the edge label it follows, and
/// the direction.
struct TraversalWalk {
    start_id: NodeId,
    edge_label: String,
    direction: String,
    include_vectors: bool,
}

/// A cursor-mode `traverse` page: the cursor it continues and the DFS
/// window (pinned snapshot, offset) it covers.
struct TraverseCursorPage {
    cursor: CursorPage<'static>,
    window: TraversePage,
}

/// The resolved, clamped paging window of one offset-paged `traverse` call,
/// shared by its unscoped DFS and namespace-scoped BFS paths.
#[derive(Clone, Copy)]
struct TraversePage {
    depth: usize,
    limit: usize,
    offset: usize,
    temporal: Option<(Timestamp, Timestamp)>,
    /// One request-scoped wallclock for every entity in the response
    /// (Issue #3391).
    now: Timestamp,
}

impl AletheiaMcpServer {
    /// Create a new MCP server wrapping a AletheiaDB instance.
    ///
    /// # Authentication
    ///
    /// This constructor is the **embedded/programmatic** entry point and is
    /// deliberately source-compatible with pre-#3350 behavior: it runs in
    /// anonymous mode (no authentication — a Rust caller holding the
    /// `Arc<AletheiaDB>` can already do anything the tools can). Serving
    /// deployments should use [`with_auth`](Self::with_auth); the
    /// `aletheia-mcp` binary requires authentication by default.
    ///
    /// # Arguments
    ///
    /// * `db` - An `Arc` wrapping the initialized database instance.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use std::sync::Arc;
    /// use aletheiadb::AletheiaDB;
    /// use aletheiadb::mcp::AletheiaMcpServer;
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let db = Arc::new(AletheiaDB::new()?);
    /// let server = AletheiaMcpServer::new(db);
    /// # Ok(())
    /// # }
    /// ```
    pub fn new(db: Arc<AletheiaDB>) -> Self {
        Self {
            db,
            max_batch_operations: DEFAULT_MAX_BATCH_OPERATIONS,
            max_designate_targets: DEFAULT_MAX_DESIGNATE_TARGETS,
            max_priority_properties: budget::DEFAULT_MAX_PRIORITY_PROPERTIES,
            auth: SessionAuth::Anonymous,
            cursors: Arc::new(CursorManager::new()),
            query_limits: Arc::new(QueryLimitsConfig::default()),
            limit_counters: Arc::new(LimitCounters::default()),
            in_flight_queries: Arc::new(AtomicUsize::new(0)),
            workers: Arc::new(WorkerPool::new()),
            #[cfg(feature = "embeddings")]
            embedder: None,
        }
    }

    /// Configure the embedding-model handle used by the embedding tools
    /// (Issue #2906).
    ///
    /// The embedding tools are advertised unconditionally, but they only
    /// produce embeddings once a model is configured here; until then they
    /// return `FAILED_PRECONDITION`. A model is deliberately NOT built
    /// implicitly (e.g. from an env var) inside [`new`](Self::new) /
    /// [`with_auth`](Self::with_auth) because loading a model can download
    /// weights and block — unacceptable for the many embedded/test callers of
    /// those constructors. Serving deployments call this explicitly after
    /// building the [`Embedder`](crate::embeddings::Embedder).
    #[cfg(feature = "embeddings")]
    #[must_use = "with_embedder returns a new server; discarding it drops the configured model"]
    pub fn with_embedder(mut self, embedder: Arc<crate::embeddings::Embedder>) -> Self {
        self.embedder = Some(embedder);
        self
    }

    /// Override the per-query resource limits for the `query` tool (Issue
    /// #3368): the wall-clock timeout, result-row, and result-byte defaults +
    /// operator ceilings that a per-call `limits` override is folded against.
    ///
    /// Defaults are [`QueryLimitsConfig::default`] (enabled, generous). Pass
    /// [`QueryLimitsConfig::disabled`] to turn all enforcement off (unlimited,
    /// per-call overrides ignored).
    #[must_use]
    pub fn with_query_limits(mut self, limits: QueryLimitsConfig) -> Self {
        self.query_limits = Arc::new(limits);
        self
    }

    /// Snapshot of the per-dimension over-limit termination counters (Issue
    /// #3368 observability): how many `query` calls were terminated by the
    /// wall-clock timeout or rejected by the response-byte cap, and how many
    /// per-call overrides were rejected for exceeding an operator ceiling.
    ///
    /// Surfacing these through `database_stats` needs a storage-layer counter
    /// and is a cross-lane follow-up; this MCP-surface accessor is the interim.
    #[must_use]
    pub fn limit_termination_counts(&self) -> LimitCountsSnapshot {
        self.limit_counters.snapshot()
    }

    /// Override the cursor lifecycle bounds (Issue #3360): the continuation
    /// cursor TTL and the per-connection cap on concurrently live cursors.
    /// Defaults are a 5-minute TTL and 128 live cursors.
    #[must_use]
    pub fn with_cursor_config(mut self, ttl: std::time::Duration, max_live_cursors: usize) -> Self {
        self.cursors = Arc::new(CursorManager::with_config(ttl, max_live_cursors));
        self
    }

    /// Override the maximum number of operations accepted by a single
    /// `apply_batch` call (default: 1000, Issue #3231). An over-limit batch
    /// is rejected before any operation runs, with the limit echoed in the
    /// structured error's `details` (per the #3226 completeness convention).
    ///
    /// The cap is an MCP-surface payload bound; the core transaction buffer
    /// keeps its own independent DoS ceiling (50,000 ops).
    #[must_use]
    pub fn with_max_batch_operations(mut self, max_batch_operations: usize) -> Self {
        self.max_batch_operations = max_batch_operations;
        self
    }

    /// Override the maximum number of designation targets accepted by a single
    /// `designate_subject` call (default: 1000, Issue #3701). An over-limit
    /// request is rejected before any registry mutation, with the limit echoed
    /// in the structured error's `details` (per the #3226 completeness
    /// convention).
    ///
    /// The cap is an MCP-surface payload bound mirroring
    /// [`with_max_batch_operations`](Self::with_max_batch_operations), guarding
    /// against an unbounded `targets` array being used as a DoS vector.
    #[must_use]
    pub fn with_max_designate_targets(mut self, max_designate_targets: usize) -> Self {
        self.max_designate_targets = max_designate_targets;
        self
    }

    /// Override the maximum number of entries accepted in a `priority_properties`
    /// token-budget array (default: 1024, Issue #3583).
    ///
    /// `priority_properties` (Issue #3353) names the property keys a budgeted
    /// read protects from elision. It is consulted for every property of every
    /// returned entity, so an unbounded array is a denial-of-service vector:
    /// this cap rejects an over-long array up front with a structured
    /// `INVALID_ARGUMENT` error (naming the cap and the given length) before any
    /// shaping runs, keeping response-shaping cost bounded regardless of caller
    /// input. The per-key lookup itself is O(1); this cap additionally bounds the
    /// one-time cost of validating the array and building the lookup set.
    #[must_use = "with_max_priority_properties returns a new server; discarding it drops the configured limit"]
    pub fn with_max_priority_properties(mut self, max_priority_properties: usize) -> Self {
        self.max_priority_properties = max_priority_properties;
        self
    }

    /// Create an MCP server with authentication and role-based
    /// authorization (Issue #3350, Phase 2).
    ///
    /// The MCP transport is stdio, so the credential is **session-scoped**:
    /// supplied once at construction (see
    /// [`McpAuthConfig::with_credential`]) and re-verified against the
    /// [`AuthStore`](crate::auth::AuthStore) on every tool call, so a
    /// revocation in the (possibly HTTP-shared) store takes effect on the
    /// next call.
    ///
    /// Behavior per [`AuthMode`]:
    ///
    /// - `Required` + valid credential → every tool call is authorized
    ///   against the principal's role (see the matrix in
    ///   `docs/guides/access-control-matrix.md`).
    /// - `Required` + missing/invalid/revoked credential → the server still
    ///   serves, but **every** tool call (including unknown tool names)
    ///   returns the uniform `UNAUTHENTICATED` error.
    /// - `Anonymous` → full access, exactly like [`new`](Self::new); a
    ///   prominent warning is emitted on stderr (never stdout — that is the
    ///   MCP protocol channel).
    pub fn with_auth(db: Arc<AletheiaDB>, auth: McpAuthConfig) -> Self {
        if auth.mode() == AuthMode::Anonymous {
            // PROMINENT warning: the operator explicitly opted out of auth.
            // stderr only — stdout carries the MCP protocol.
            eprintln!(
                "WARNING: AUTHENTICATION IS DISABLED (auth mode: anonymous). \
                 Every MCP tool call has full, unauthenticated access to the \
                 database. Do not expose this server to untrusted callers."
            );
        }
        Self {
            db,
            max_batch_operations: DEFAULT_MAX_BATCH_OPERATIONS,
            max_designate_targets: DEFAULT_MAX_DESIGNATE_TARGETS,
            max_priority_properties: budget::DEFAULT_MAX_PRIORITY_PROPERTIES,
            auth: SessionAuth::from(auth),
            cursors: Arc::new(CursorManager::new()),
            query_limits: Arc::new(QueryLimitsConfig::default()),
            limit_counters: Arc::new(LimitCounters::default()),
            in_flight_queries: Arc::new(AtomicUsize::new(0)),
            workers: Arc::new(WorkerPool::new()),
            #[cfg(feature = "embeddings")]
            embedder: None,
        }
    }

    /// This server, acting for one caller whose key the transport has already
    /// verified.
    ///
    /// A server that shares one instance between callers uses this for each
    /// request: the clone keeps the shared cursors, limits and in-flight
    /// count, stamps `principal` on what it writes, and checks its role like
    /// [`with_auth`](Self::with_auth) does. The key is not verified again, so
    /// do not keep the clone after the request.
    #[must_use]
    pub fn for_principal(&self, principal: Principal) -> Self {
        Self {
            auth: SessionAuth::Verified(principal),
            ..self.clone()
        }
    }

    /// The verified session principal, if any.
    ///
    /// Re-verifies the session credential against the store, so a revoked
    /// key yields `None`. Always `None` in anonymous mode. Principal `id`
    /// and `name` are safe to log or stamp into provenance; key material
    /// never reaches this type.
    pub fn session_principal(&self) -> Option<Principal> {
        self.auth.principal()
    }

    /// Get a reference to the underlying database.
    ///
    /// Useful if you need to access the database directly for operations not exposed via MCP.
    pub fn db(&self) -> &Arc<AletheiaDB> {
        &self.db
    }

    // ========================================================================
    // Public Tool Methods (for testing and direct access)
    // ========================================================================

    /// Extract text content from a CallToolResult.
    ///
    /// Returns an error JSON string if the result contains no text content.
    pub(crate) fn extract_text(result: CallToolResult) -> String {
        result
            .content
            .first()
            .and_then(|c| c.as_text().map(|s| s.text.clone()))
            .unwrap_or_else(|| {
                json!({
                    "error": McpError::new(McpErrorCode::Internal, "No content in response")
                        .to_json()
                })
                .to_string()
            })
    }

    /// Get a node by its ID.
    ///
    /// Returns the node's label and all properties in JSON format.
    ///
    /// # Output Format
    ///
    /// ```json
    /// {
    ///   "id": 123,
    ///   "label": "Person",
    ///   "properties": {
    ///     "name": "Alice",
    ///     "age": 30
    ///   }
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns a JSON object with a structured "error" object if the node is
    /// not found (Issue #3234 error contract):
    /// ```json
    /// {
    ///   "error": {
    ///     "code": "NOT_FOUND",
    ///     "message": "Storage error: Node not found: Node(123)",
    ///     "retriable": false
    ///   }
    /// }
    /// ```
    pub fn get_node(&self, req: GetNodeRequest) -> String {
        Self::extract_text(self.run_get_node(req, None).into_call_result())
    }

    /// Create a new node.
    ///
    /// Creates a node with the specified label and optional properties.
    /// Returns the created node's ID and details in JSON format.
    ///
    /// # Example Request
    ///
    /// ```rust
    /// use aletheiadb::mcp::CreateNodeRequest;
    /// use std::collections::HashMap;
    /// use serde_json::json;
    ///
    /// let mut props = HashMap::new();
    /// props.insert("name".to_string(), json!("Alice"));
    ///
    /// let req = CreateNodeRequest {
    ///     label: "Person".to_string(),
    ///     properties: Some(props),
    ///     valid_time: None,
    ///     provenance: None,
    ///     derived_from: None,
    ///     namespace: None,
    /// };
    /// ```
    ///
    /// # Output Format
    ///
    /// Returns the complete node object including the newly assigned ID.
    ///
    /// ```json
    /// {
    ///   "id": 1,
    ///   "label": "Person",
    ///   "properties": { "name": "Alice" }
    /// }
    /// ```
    pub fn create_node(&self, req: CreateNodeRequest) -> String {
        Self::extract_text(self.run_create_node(req).into_call_result())
    }

    /// Update a node's properties.
    ///
    /// Merges the provided properties with existing ones.
    /// - New keys are added.
    /// - Existing keys are updated.
    /// - Keys set to `null` are removed (future feature, currently sets to Null).
    ///
    /// # Output Format
    ///
    /// Returns the updated node object.
    pub fn update_node(&self, req: UpdateNodeRequest) -> String {
        Self::extract_text(self.run_update_node(req).into_call_result())
    }

    /// Generate a single dense embedding from text (Issue #2906).
    ///
    /// Returns the tool's JSON response as a string. When the `embeddings`
    /// feature is not compiled (or no model is configured) this returns the
    /// structured unavailable/precondition error rather than an embedding.
    pub fn embed_query(&self, req: EmbedQueryRequest) -> String {
        Self::extract_text(self.run_embed_query(req).into_call_result())
    }

    /// Generate per-chunk dense embeddings for multiple texts (Issue #2906).
    pub fn embed_text(&self, req: EmbedTextRequest) -> String {
        Self::extract_text(self.run_embed_text(req).into_call_result())
    }

    /// Create a node whose embedding is generated from text (Issue #2906).
    pub fn create_node_with_embedding(&self, req: CreateNodeWithEmbeddingRequest) -> String {
        Self::extract_text(self.run_create_node_with_embedding(req).into_call_result())
    }

    /// Regenerate a node's embedding property from text, preserving all other
    /// properties (Issue #2906).
    pub fn update_node_embedding(&self, req: UpdateNodeEmbeddingRequest) -> String {
        Self::extract_text(self.run_update_node_embedding(req).into_call_result())
    }

    /// Delete a node (safe-by-default).
    ///
    /// Permanently removes the node from the current state. Historical versions
    /// remain accessible via time-travel queries.
    ///
    /// Mirrors Cypher's `DETACH DELETE` contract (Issue #3209): if the node has
    /// connected edges and `detach` is not `true`, the deletion is **refused**
    /// and the JSON response reports `connected_edges` (the number of edges that
    /// would be orphaned) so the caller can decide. Pass `detach: true` to delete
    /// the node together with all connected edges; the response then reports
    /// `edges_removed`. A node with no connected edges always deletes cleanly.
    pub fn delete_node(&self, req: DeleteNodeRequest) -> String {
        Self::extract_text(self.run_delete_node(req).into_call_result())
    }

    /// Retract a node as of a valid time (Issue #3230).
    ///
    /// Closes the node's valid-time interval at `valid_time` (default: now)
    /// WITHOUT deleting its history: `AS OF VALID_TIME` queries strictly
    /// before that instant still return the node, and `AS OF SYSTEM_TIME`
    /// queries positioned before the retraction still show it open-ended.
    ///
    /// Mirrors the `delete_node` DETACH contract (Issue #3209): if the node
    /// has connected edges and `detach` is not `true`, the retraction is
    /// **refused** and the JSON response reports `connected_edges`. Pass
    /// `detach: true` to co-retract every connected edge at the same valid
    /// time; the response then reports `edges_retracted`. Re-retracting an
    /// already-retracted node is an idempotent no-op returning the existing
    /// interval with `already_retracted: true`.
    pub fn retract_node(&self, req: RetractNodeRequest) -> String {
        Self::extract_text(self.run_retract_node(req).into_call_result())
    }

    /// Retract an edge as of a valid time (Issue #3230).
    ///
    /// See [`retract_node`](Self::retract_node) for the bi-temporal
    /// semantics and idempotency; edges have no detach concern.
    pub fn retract_edge(&self, req: RetractEdgeRequest) -> String {
        Self::extract_text(self.run_retract_edge(req).into_call_result())
    }

    /// Delete a node and all its connected edges (cascade delete).
    ///
    /// Removes the node and any edges connected to it, maintaining referential integrity.
    pub fn delete_node_cascade(&self, req: DeleteNodeCascadeRequest) -> String {
        Self::extract_text(self.run_delete_node_cascade(req).into_call_result())
    }

    /// List nodes with optional filtering.
    ///
    /// Supports filtering by label and pagination (limit/offset).
    /// Note: Listing all nodes without filters can be expensive on large graphs.
    pub fn list_nodes(&self, req: ListNodesRequest) -> String {
        Self::extract_text(self.run_list_nodes(req, None).into_call_result())
    }

    /// Count nodes.
    ///
    /// Returns the total number of nodes in the graph, or nodes matching a specific label.
    pub fn count_nodes(&self, req: CountNodesRequest) -> String {
        Self::extract_text(self.run_count_nodes(req).into_call_result())
    }

    /// Dispatch a tool by name from a raw JSON arguments object, returning the
    /// tool's JSON string result.
    ///
    /// Unlike the per-tool typed methods (e.g. [`get_edge`](Self::get_edge)),
    /// which call their `handle_*` directly, this routes through
    /// [`dispatch_tool`](Self::dispatch_tool) so the raw-argument-driven
    /// cross-cutting read features apply: the Issue #3353 token-budget shaping
    /// (`max_response_tokens` / `max_response_bytes` / `priority_properties`)
    /// and the Issue #3360 snapshot-anchored cursor paging (`use_cursor` /
    /// `cursor`), both of which are read off the raw arguments and are therefore
    /// invisible to the typed request structs. On the embedded/anonymous
    /// [`AletheiaMcpServer::new`] path the built-in tool authorization is a
    /// no-op; a caller that has authorized the tool out-of-band (e.g. the
    /// autumn-web HTTP surface's own RBAC gate) gets the same result a direct
    /// `handle_*` would produce when neither budget nor cursor is present.
    ///
    // exposed for autumn-web migration (Issue #3524)
    pub fn dispatch_tool_json(&self, name: &str, args: serde_json::Value) -> String {
        Self::extract_text(self.dispatch_tool(name, args))
    }

    /// The error JSON for an `as_of_*` argument that `tool` does not take, or
    /// `None` when `args` has none (Issue #4045).
    ///
    /// [`dispatch_tool_json`](Self::dispatch_tool_json) makes this check itself.
    /// It is for a surface that routes a call by typed fields, which drop the
    /// key before dispatch sees it.
    #[must_use]
    pub fn unsupported_as_of(tool: &str, args: &serde_json::Value) -> Option<String> {
        as_of_guard::refuse_unsupported(tool, args)
            .map(|err| json!({ "error": err.to_json() }).to_string())
    }

    /// The error JSON for an argument that the create or update tool `tool`
    /// does not take, or `None` when it takes them all or is another tool.
    ///
    /// [`dispatch_tool_json`](Self::dispatch_tool_json) makes this check itself,
    /// like [`unsupported_as_of`](Self::unsupported_as_of).
    #[must_use]
    pub fn unknown_write_argument(tool: &str, args: &serde_json::Value) -> Option<String> {
        unknown_argument::refuse_unknown(tool, args)
            .map(|err| json!({ "error": err.to_json() }).to_string())
    }

    /// Does `tool` refuse an argument that its schema does not list? A surface
    /// can skip parsing the arguments of any other tool.
    #[must_use]
    pub fn takes_only_known_arguments(tool: &str) -> bool {
        unknown_argument::takes_only_known_arguments(tool)
    }

    /// Every advertised tool's classified [`AccessClass`], exposed for
    /// external conformance sweeps (e.g. the Issue #3355 replica read-only
    /// enforcement test) without depending on the crate-private
    /// `TOOL_ACCESS_CLASSES` table directly.
    #[must_use]
    pub fn tool_access_classes() -> Vec<(&'static str, AccessClass)> {
        super::auth::TOOL_ACCESS_CLASSES.to_vec()
    }

    /// Every advertised tool's name and `inputSchema`, in catalog order.
    ///
    /// The daemon's `/mcp` endpoint advertises these same schemas, so both MCP
    /// transports describe one argument shape (Issue #4009).
    #[must_use]
    pub fn tool_input_schemas() -> Vec<(String, serde_json::Map<String, serde_json::Value>)> {
        tool_definitions()
            .into_iter()
            .map(|tool| {
                (
                    tool.name.into_owned(),
                    Arc::unwrap_or_clone(tool.input_schema),
                )
            })
            .collect()
    }

    /// Get an edge by its ID.
    ///
    /// Returns the edge's source, target, label, and properties.
    pub fn get_edge(&self, req: GetEdgeRequest) -> String {
        Self::extract_text(self.run_get_edge(req).into_call_result())
    }

    /// Create a new edge.
    ///
    /// Establishes a relationship between two existing nodes.
    /// Fails if either source or target node does not exist.
    pub fn create_edge(&self, req: CreateEdgeRequest) -> String {
        Self::extract_text(self.run_create_edge(req).into_call_result())
    }

    /// Update an edge's properties.
    ///
    /// Merges properties similar to `update_node`.
    pub fn update_edge(&self, req: UpdateEdgeRequest) -> String {
        Self::extract_text(self.run_update_edge(req).into_call_result())
    }

    /// Delete an edge.
    ///
    /// Removes the relationship between two nodes.
    pub fn delete_edge(&self, req: DeleteEdgeRequest) -> String {
        Self::extract_text(self.run_delete_edge(req).into_call_result())
    }

    /// List edges.
    ///
    /// Lists edges with pagination. Note that filtering edges by label without a start node is not currently efficient.
    pub fn list_edges(&self, req: ListEdgesRequest) -> String {
        Self::extract_text(self.run_list_edges(req).into_call_result())
    }

    /// Count edges.
    ///
    /// Returns the total number of edges in the graph.
    pub fn count_edges(&self, req: CountEdgesRequest) -> String {
        Self::extract_text(self.run_count_edges(req).into_call_result())
    }

    /// Get outgoing edges from a node.
    ///
    /// Returns all edges starting from the specified node. Can be filtered by edge label.
    pub fn get_outgoing_edges(&self, req: GetOutgoingEdgesRequest) -> String {
        Self::extract_text(self.run_get_outgoing_edges(req, None).into_call_result())
    }

    /// Get incoming edges to a node.
    ///
    /// Returns all edges ending at the specified node. Can be filtered by edge label.
    pub fn get_incoming_edges(&self, req: GetIncomingEdgesRequest) -> String {
        Self::extract_text(self.run_get_incoming_edges(req, None).into_call_result())
    }

    /// Get the complete version history of a node.
    ///
    /// Returns all versions in chronological order (oldest first), including
    /// each version's write-time provenance bundle when present (Issue #3224).
    pub fn get_node_history(&self, req: GetNodeHistoryRequest) -> String {
        Self::extract_text(self.run_get_node_history(req).into_call_result())
    }

    /// Get the complete version history of an edge.
    ///
    /// Returns all versions in chronological order (oldest first), including
    /// each version's write-time provenance bundle when present (Issue #3224).
    pub fn get_edge_history(&self, req: GetEdgeHistoryRequest) -> String {
        Self::extract_text(self.run_get_edge_history(req).into_call_result())
    }

    /// Traverse the graph.
    ///
    /// Performs a multi-hop traversal starting from a node, following edges of a specific type.
    /// Returns the path and the final nodes found.
    pub fn traverse(&self, req: TraverseRequest) -> String {
        Self::extract_text(self.run_traverse(req, None).into_call_result())
    }

    /// Create (register) an agent-scoped namespace (Issue #3349, PR3b).
    ///
    /// Returns the created `{name, description, created_at}`; a duplicate name
    /// (or the implicit `default`) is a `CONFLICT`, a malformed/reserved name is
    /// `INVALID_ARGUMENT`.
    pub fn create_namespace(&self, req: CreateNamespaceRequest) -> String {
        Self::extract_text(self.run_create_namespace(req).into_call_result())
    }

    /// List all registered namespaces with per-namespace counts (Issue #3349,
    /// PR3b).
    pub fn list_namespaces(&self, req: ListNamespacesRequest) -> String {
        Self::extract_text(self.run_list_namespaces(req))
    }

    /// Describe a single namespace by name (Issue #3349, PR3b). An unregistered
    /// name is `NOT_FOUND` (`details.namespace`).
    pub fn describe_namespace(&self, req: DescribeNamespaceRequest) -> String {
        Self::extract_text(self.run_describe_namespace(req).into_call_result())
    }

    /// ADMIN. Designate a GDPR erasure subject over one or more targets
    /// (Issue #3359, Slice 4b). The first Admin-class MCP tool.
    pub fn designate_subject(&self, req: DesignateSubjectRequest) -> String {
        Self::extract_text(self.run_designate_subject(req).into_call_result())
    }

    /// ADMIN. Irreversibly erase a designated subject and return a signed
    /// erasure attestation (Issue #3359, Slice 4b).
    pub fn erase_subject(&self, req: EraseSubjectRequest) -> String {
        Self::extract_text(self.run_erase_subject(req).into_call_result())
    }

    /// Find similar nodes.
    ///
    /// Performs a K-Nearest Neighbors (k-NN) search using vector embeddings.
    ///
    /// # Prerequisites
    ///
    /// A vector index must be enabled on the target property using `enable_vector_index`
    /// before this method can be used.
    ///
    /// # Output Format
    ///
    /// Returns a list of matches with their similarity scores.
    ///
    /// ```json
    /// {
    ///   "results": [
    ///     {
    ///       "node": {
    ///         "id": 123,
    ///         "label": "Document",
    ///         "properties": { "title": "..." }
    ///       },
    ///       "score": 0.95
    ///     }
    ///   ],
    ///   "count": 1
    /// }
    /// ```
    pub fn find_similar(&self, req: FindSimilarRequest) -> String {
        Self::extract_text(self.run_find_similar(req, None).into_call_result())
    }

    /// Enable vector index.
    ///
    /// Configures and builds an HNSW index on a specific property, enabling semantic search.
    /// This is a prerequisite for `find_similar`.
    ///
    /// # Arguments
    ///
    /// * `property_name`: The property to index (e.g., "embedding").
    /// * `dimensions`: The size of the vector (e.g., 1536 for OpenAI).
    /// * `distance_metric`: "cosine" (default), "euclidean", or "dot".
    ///
    /// # Output Format
    ///
    /// Returns a success confirmation.
    ///
    /// ```json
    /// {
    ///   "success": true,
    ///   "property_name": "embedding",
    ///   "dimensions": 1536,
    ///   "distance_metric": "cosine"
    /// }
    /// ```
    pub fn enable_vector_index(&self, req: EnableVectorIndexRequest) -> String {
        Self::extract_text(self.run_enable_vector_index(req).into_call_result())
    }

    /// List vector indexes.
    ///
    /// Returns a list of all active vector indexes and their configuration (dimensions, metric).
    ///
    /// # Output Format
    ///
    /// ```json
    /// {
    ///   "indexes": [
    ///     {
    ///       "property_name": "embedding",
    ///       "dimensions": 1536,
    ///       "distance_metric": "Cosine"
    ///     }
    ///   ],
    ///   "count": 1
    /// }
    /// ```
    pub fn list_vector_indexes(&self, _req: ListVectorIndexesRequest) -> String {
        Self::extract_text(self.run_list_vector_indexes())
    }

    /// Enable a property index on a label+property pair.
    pub fn enable_property_index(&self, req: EnablePropertyIndexRequest) -> String {
        Self::extract_text(self.run_enable_property_index(&req).into_call_result())
    }

    /// Drop the property index of a label+property pair.
    pub fn drop_property_index(&self, req: DropPropertyIndexRequest) -> String {
        Self::extract_text(self.run_drop_property_index(&req).into_call_result())
    }

    /// List all property indexes.
    pub fn list_property_indexes(&self, _req: ListPropertyIndexesRequest) -> String {
        Self::extract_text(self.run_list_property_indexes())
    }

    /// Enable a uniqueness constraint on a label+property pair.
    pub fn enable_unique_constraint(&self, req: EnableUniqueConstraintRequest) -> String {
        Self::extract_text(self.run_enable_unique_constraint(req).into_call_result())
    }

    /// List all active uniqueness constraints.
    pub fn list_unique_constraints(&self, _req: ListUniqueConstraintsRequest) -> String {
        Self::extract_text(self.run_list_unique_constraints())
    }

    /// Get node at a specific time.
    ///
    /// Performs a time-travel query to retrieve the state of a node at a specific valid time and transaction time.
    pub fn get_node_at_time(&self, req: GetNodeAtTimeRequest) -> String {
        Self::extract_text(self.run_get_node_at_time(req).into_call_result())
    }

    /// Get edge at a specific time.
    ///
    /// Performs a time-travel query to retrieve the state of an edge at a specific valid time and transaction time.
    pub fn get_edge_at_time(&self, req: GetEdgeAtTimeRequest) -> String {
        Self::extract_text(self.run_get_edge_at_time(req).into_call_result())
    }

    /// Find nodes by label (and optional exact property match) as of a
    /// bi-temporal point (Issue #3236).
    ///
    /// The entry-point resolver for "the Person named Alice, as of
    /// 2024-01-01" when no `NodeId` is known: each returned node is
    /// reconstructed as it existed at `(valid_time, transaction_time)`.
    pub fn find_nodes_at_time(&self, req: FindNodesAtTimeRequest) -> String {
        Self::extract_text(self.run_find_nodes_at_time(req).into_call_result())
    }

    /// Discover the graph's schema: distinct node labels and edge types,
    /// their counts, and the property keys observed on each.
    ///
    /// With no `as_of_*` fields, returns the current-state schema. With
    /// either field set, returns the schema as it existed at that bi-temporal
    /// instant. Never errors on an empty database.
    pub fn get_schema(&self, req: GetSchemaRequest) -> String {
        Self::extract_text(self.run_get_schema(req).into_call_result())
    }

    /// Report the dataset's queryable bi-temporal extent: earliest/latest
    /// valid-time and transaction-time bounds across all recorded history
    /// (including expired/superseded versions), as RFC3339 strings.
    ///
    /// Pass `by_label: true` for a per-node-label / per-edge-type breakdown.
    /// An empty database returns explicit `null` bounds, never epoch 0.
    pub fn temporal_extent(&self, req: TemporalExtentRequest) -> String {
        Self::extract_text(self.run_temporal_extent(req).into_call_result())
    }

    /// Query the upstream derivation lineage of a fact (Issue #3371): "what
    /// was this fact derived from?", transitively — the evidence chain.
    pub fn lineage_upstream(&self, req: crate::mcp::tools::LineageQueryRequest) -> String {
        Self::extract_text(self.run_lineage_query(req, true).into_call_result())
    }

    /// Query the downstream derivation lineage of a fact (Issue #3371): "what
    /// has been derived from this fact?", transitively — the blast radius.
    pub fn lineage_downstream(&self, req: crate::mcp::tools::LineageQueryRequest) -> String {
        Self::extract_text(self.run_lineage_query(req, false).into_call_result())
    }

    /// Get a holistic database statistics snapshot.
    ///
    /// Returns current graph size, bi-temporal depth (version counts and
    /// anchor/delta compression), storage-tier presence/distribution
    /// (hot / warm-cache / cold), and WAL durability state in a single call.
    /// Thin aggregator over [`AletheiaDB::stats`] — all values are O(1)/cached
    /// counter reads, never a version scan.
    pub fn database_stats(&self, req: DatabaseStatsRequest) -> String {
        // Native/MCP path: derive the per-principal breakdown visibility from
        // the MCP session principal (anonymous mode is fully privileged →
        // included). The HTTP route authenticates independently and must call
        // `database_stats_with_visibility` with its own principal's role.
        self.database_stats_with_visibility(req, self.caller_is_admin())
    }

    /// `database_stats` with an explicit decision on whether the changefeed
    /// per-principal identity breakdown is included (Issue #3678).
    ///
    /// The HTTP `GET /database_stats` route authenticates independently of the
    /// MCP session, so it computes admin-ness from its own
    /// `Authorized<MetricsClass>` principal and threads it here. A non-admin
    /// caller receives the scalar aggregates but not the per-principal roster.
    #[must_use]
    pub fn database_stats_with_visibility(
        &self,
        _req: DatabaseStatsRequest,
        include_per_principal: bool,
    ) -> String {
        Self::extract_text(self.run_database_stats(include_per_principal))
    }

    /// Whether the current MCP session principal may see admin-gated details
    /// (Issue #3678). Anonymous mode has no session principal and is fully
    /// privileged, so it returns `true`; an authenticated session returns
    /// `true` only for the `admin` role.
    fn caller_is_admin(&self) -> bool {
        self.session_principal()
            .is_none_or(|p| p.role.allows(crate::auth::AccessClass::Admin))
    }

    /// Test-only access to the raw `database_stats` handler, bypassing typed
    /// request construction so tests can exercise wire-level argument edge
    /// cases (null arguments, non-object arguments, unknown keys) exactly as
    /// `call_tool` delivers them. Admin-visible (per-principal breakdown
    /// included) so the argument-edge assertions are unaffected by the #3678
    /// gate.
    #[cfg(test)]
    pub(crate) fn database_stats_raw(&self, args: serde_json::Value) -> String {
        Self::extract_text(self.handle_database_stats(args, true))
    }

    /// List graph-wide changes within a transaction-time window.
    ///
    /// Enumerates the nodes and edges whose versions were committed in `[tx_from, tx_to)`,
    /// with optional valid-time and label filtering and stable cursor pagination. This is the
    /// discovery primitive an agent reaches for to answer "what changed since `<time>`?"
    /// without already knowing any entity IDs.
    pub fn list_changes(&self, req: ListChangesRequest) -> String {
        Self::extract_text(self.run_list_changes(req).into_call_result())
    }

    /// Long-poll for the next committed changes (the push changefeed's blocking
    /// surface, Issue #3375).
    ///
    /// Stateless per call: subscribe to the push feed, optionally catch up from a
    /// prior `from_token` via [`list_changes`](Self::list_changes), and otherwise
    /// block up to `timeout_ms` (default 25000, hard cap 60000) for the next
    /// matching commit. A timeout returns an empty `changes` array with
    /// `timed_out: true` and a `resume_token` to poll again; a lagged
    /// subscription returns a retriable `RESOURCE_EXHAUSTED` carrying the
    /// `resume_token` to resume losslessly via `list_changes`.
    ///
    /// This tool is deliberately excluded from the #3368 per-read timeout /
    /// #3353 token-budget / #3360 cursor wrappers — a long-poll is expected to
    /// block, so those cross-cutting read features would truncate or abort it.
    pub fn await_changes(&self, req: AwaitChangesRequest) -> String {
        self.await_changes_for_principal(req, None)
    }

    /// Long-poll for changes on behalf of an explicit principal (Issue #3678).
    ///
    /// Used by the HTTP `/changes/await` projection, which authenticates the
    /// caller at the route and threads that principal id here so the per-principal
    /// changefeed quota is enforced on the HTTP surface too (the native stdio path
    /// resolves the principal from the MCP session instead, via
    /// [`session_principal`](Self::session_principal)). Passing `None` falls back
    /// to the session principal (or the shared `"anonymous"` bucket).
    pub fn await_changes_for_principal(
        &self,
        req: AwaitChangesRequest,
        principal_key: Option<String>,
    ) -> String {
        Self::extract_text(self.run_await_changes(req, principal_key))
    }

    /// Event-driven async counterpart to [`await_changes_for_principal`]
    /// (Issue #3673).
    ///
    /// Waits on the changefeed via the `recv_async` Notify path, so the long-poll
    /// pins **no** Tokio worker for its duration and releases its per-principal
    /// slot immediately when the caller's future is dropped (HTTP client
    /// disconnect). Used by the HTTP `/changes/await` projection; the native MCP
    /// `call_tool` seam routes through [`dispatch_await_changes_async`](Self::dispatch_await_changes_async)
    /// directly. Behavior (delivery / resume / timeout / lagged semantics) is
    /// identical to the sync entry — only the wait mechanism differs.
    pub async fn await_changes_for_principal_async(
        &self,
        req: AwaitChangesRequest,
        principal_key: Option<String>,
    ) -> String {
        Self::extract_text(self.run_await_changes_async(req, principal_key).await)
    }

    /// Execute a hybrid query.
    ///
    /// Combines **graph traversal**, **vector similarity**, and **temporal filtering** into a single query.
    /// This is the most powerful tool for "reasoning" about data.
    ///
    /// # Capabilities
    ///
    /// - **Start**: From a specific node (`start_node_id`) OR by vector search (`query_embedding`).
    /// - **Traverse**: Follow edges (`traverse_edge`) for `traverse_depth` hops.
    /// - **Filter**: By time (`valid_time`, `transaction_time`) and label (`filter_label`).
    /// - **Rank**: Keep the `top_k` results nearest to `query_embedding`.
    ///
    /// The parts combine freely. An argument that has no effect in the request
    /// (such as `top_k` without `query_embedding`) is an `INVALID_ARGUMENT`.
    ///
    /// A time (`valid_time`, `transaction_time` or both) applies to every node,
    /// edge, label and embedding read; a missing one is now. A vector search at
    /// a past time compares every node of that time, so it costs more than a
    /// current one, which uses the index.
    ///
    /// # Example Scenarios
    ///
    /// 1. **"Find similar documents written by Alice"**
    ///    - Start at Alice (`start_node_id`)
    ///    - Traverse `WROTE` edges
    ///    - Rank by similarity to `query_embedding`
    ///
    /// 2. **"Find papers about AI published last year"**
    ///    - Vector search (`query_embedding`)
    ///    - Filter by `valid_time`
    ///
    /// # Output Format
    ///
    /// Returns a list of hybrid results containing the node, optional score, path, and timestamp.
    ///
    /// ```json
    /// {
    ///   "results": [
    ///     {
    ///       "node": { "id": 10, "label": "Document", "properties": {...} },
    ///       "similarity_score": 0.92,
    ///       "traversal_path": [1, 5, 10],
    ///       "timestamp": "2023-01-01T12:00:00Z"
    ///     }
    ///   ],
    ///   "count": 1
    /// }
    /// ```
    pub fn hybrid_query(&self, req: HybridQueryRequest) -> String {
        let result = self.hybrid_scope(&req.namespace).and_then(|scope| {
            self.run_hybrid_query(
                req,
                HybridFilters {
                    scope,
                    prov_filter: None,
                    #[cfg(feature = "semantic-retrieval-fusion")]
                    fusion_policy: None,
                },
            )
        });
        Self::extract_text(result.into_call_result())
    }

    /// Execute a read-only declarative query (Cypher or AQL).
    ///
    /// Returns the engine's structured rows plus column metadata as JSON, or a
    /// structured `{error:{kind,code,retriable,message,clause?,language}}`
    /// payload (`kind` per the query tool's own contract, `code`/`retriable`
    /// per the uniform Issue #3234 error contract). Mutating statements are
    /// rejected before execution and never write.
    pub fn query(&self, req: QueryRequest) -> String {
        let result = self
            .parse_opt_scope(&req.namespace)
            .and_then(|scope| self.run_query(req, scope, None));
        Self::extract_text(result.into_call_result())
    }

    // ========================================================================
    // Helper methods for converting between AletheiaDB and MCP types
    // ========================================================================

    fn interned_to_string(&self, interned: crate::core::InternedString) -> String {
        GLOBAL_INTERNER.resolve_or_else(interned, || format!("<unknown:{}>", interned.as_u32()))
    }

    /// Look up the provenance bundle and temporal bounds for the *exact*
    /// version already captured in `version_id` (a `Node`/`Edge` snapshot's
    /// `current_version`), rather than re-resolving "whichever version is
    /// current now". This keeps the returned metadata consistent with the
    /// properties already read from that same snapshot, even under a
    /// concurrent write -- and makes the bounds correct for point-in-time
    /// reads, which set `current_version` to the matched historical version.
    ///
    /// A lookup failure (e.g. a corrupted or unreachable cold-storage record)
    /// is logged rather than silently treated as "no metadata": that
    /// distinction matters because an MCP caller has no other way to tell
    /// the two cases apart. Best-effort here (returning `None`s rather than
    /// failing the whole response) is deliberate: a single-node lookup or a
    /// bulk endpoint like `list_nodes`/`traverse` should not fail entirely
    /// because one entry's metadata couldn't be read.
    ///
    /// `now` is the request-scoped wallclock captured once per tool call
    /// (Issue #3391), so every entity in one response evaluates `is_current`
    /// against the same instant.
    fn lookup_node_read_metadata(
        &self,
        version_id: VersionId,
        now: Timestamp,
    ) -> (Option<Provenance>, Option<TemporalBounds>) {
        match self.db.get_node_version_read_metadata(version_id) {
            Ok(Some((provenance, interval))) => (
                provenance,
                Some(TemporalBounds::from_interval_at(&interval, now)),
            ),
            Ok(None) => {
                eprintln!(
                    "Warning: node version {} not found in any tier; omitting provenance/temporal",
                    version_id.as_u64()
                );
                (None, None)
            }
            Err(e) => {
                eprintln!(
                    "Warning: failed to load metadata for node version {}: {}",
                    version_id.as_u64(),
                    e
                );
                (None, None)
            }
        }
    }

    /// Edge counterpart of [`lookup_node_read_metadata`](Self::lookup_node_read_metadata).
    fn lookup_edge_read_metadata(
        &self,
        version_id: VersionId,
        now: Timestamp,
    ) -> (Option<Provenance>, Option<TemporalBounds>) {
        match self.db.get_edge_version_read_metadata(version_id) {
            Ok(Some((provenance, interval))) => (
                provenance,
                Some(TemporalBounds::from_interval_at(&interval, now)),
            ),
            Ok(None) => {
                eprintln!(
                    "Warning: edge version {} not found in any tier; omitting provenance/temporal",
                    version_id.as_u64()
                );
                (None, None)
            }
            Err(e) => {
                eprintln!(
                    "Warning: failed to load metadata for edge version {}: {}",
                    version_id.as_u64(),
                    e
                );
                (None, None)
            }
        }
    }

    fn node_to_response(
        &self,
        node: &crate::core::Node,
        include_vectors: bool,
        now: Timestamp,
    ) -> NodeResponse {
        let (provenance, temporal) = self.lookup_node_read_metadata(node.current_version, now);
        NodeResponse {
            id: node.id.as_u64(),
            version_id: self
                .db
                .node_fact_version(node.current_version)
                .map(VersionId::as_u64),
            label: self.interned_to_string(node.label),
            properties: self.property_map_to_json(&node.properties, include_vectors),
            namespace: Self::namespace_field(node.namespace()),
            provenance,
            temporal,
        }
    }

    /// Render an entity's namespace as the first-class response field
    /// (Issue #3349): `None` for the implicit `default` namespace — so a
    /// single-agent (`default`-only) response stays byte-identical to
    /// pre-namespace behavior — and `Some(name)` for any non-default namespace.
    fn namespace_field(ns: crate::core::namespace::Namespace) -> Option<String> {
        if ns.is_default() {
            None
        } else {
            Some(ns.into_string())
        }
    }

    fn edge_to_response(
        &self,
        edge: &crate::core::Edge,
        include_vectors: bool,
        now: Timestamp,
    ) -> EdgeResponse {
        let (provenance, temporal) = self.lookup_edge_read_metadata(edge.current_version, now);
        EdgeResponse {
            id: edge.id.as_u64(),
            version_id: self
                .db
                .edge_fact_version(edge.current_version)
                .map(VersionId::as_u64),
            source_id: edge.source.as_u64(),
            target_id: edge.target.as_u64(),
            label: self.interned_to_string(edge.label),
            properties: self.property_map_to_json(&edge.properties, include_vectors),
            namespace: Self::namespace_field(edge.namespace()),
            provenance,
            temporal,
        }
    }

    /// Test-only accessor for the private JSON serializer (crypto-shred PR-1b
    /// erased-marker test lives in `db::crypto_shred::integration_tests`).
    #[cfg(test)]
    pub(crate) fn property_map_to_json_for_test(
        &self,
        props: &PropertyMap,
        include_vectors: bool,
    ) -> HashMap<String, serde_json::Value> {
        self.property_map_to_json(props, include_vectors)
    }

    fn property_map_to_json(
        &self,
        props: &PropertyMap,
        include_vectors: bool,
    ) -> HashMap<String, serde_json::Value> {
        let mut result = HashMap::new();
        for (key, value) in props.iter() {
            let key_str = self.interned_to_string(*key);
            // Elide engine-reserved ride-along keys (the namespace marker,
            // #3349, and crypto-shred markers) — they are surfaced as
            // first-class fields, never as user properties.
            if crate::core::namespace::is_reserved_property_key(&key_str) {
                continue;
            }
            result.insert(key_str, self.property_value_to_json(value, include_vectors));
        }
        result
    }

    fn property_value_to_json(
        &self,
        value: &PropertyValue,
        include_vectors: bool,
    ) -> serde_json::Value {
        match value {
            PropertyValue::Null => serde_json::Value::Null,
            PropertyValue::Bool(b) => serde_json::Value::Bool(*b),
            PropertyValue::Int(i) => json!(*i),
            PropertyValue::Float(f) => json!(*f),
            PropertyValue::String(s) => serde_json::Value::String(s.to_string()),
            PropertyValue::Bytes(b) => {
                // GDPR crypto-shred (Issue #3359, PR-1b): a sealed `SUBJ` envelope
                // that reaches the MCP funnel belongs to a known erasure subject.
                // Active-subject values are already unsealed to plaintext at the db
                // read boundary, so a surviving envelope is (almost always) erased —
                // render the erased descriptor (analogous to the #3220 vector-elision
                // shape) instead of leaking opaque ciphertext as base64. A `Bytes`
                // value whose subject the keyring does not recognize is treated as
                // ordinary user bytes.
                #[cfg(feature = "audit-export")]
                if let Some(descriptor) = self.sealed_value_descriptor(b) {
                    return descriptor;
                }
                serde_json::Value::String(base64::engine::general_purpose::STANDARD.encode(b))
            }
            PropertyValue::Array(arr) => serde_json::Value::Array(
                arr.iter()
                    .map(|v| self.property_value_to_json(v, include_vectors))
                    .collect(),
            ),
            PropertyValue::Vector(v) => {
                if include_vectors {
                    serde_json::Value::Array(
                        v.iter()
                            .map(|&f| serde_json::Value::from(f as f64))
                            .collect(),
                    )
                } else {
                    json!({"type": "vector", "dim": v.len(), "elided": true})
                }
            }
            PropertyValue::SparseVector(sv) => {
                if include_vectors {
                    json!({
                        "indices": sv.indices(),
                        "values": sv.values()
                    })
                } else {
                    json!({
                        "type": "sparse_vector",
                        "dim": sv.dimension(),
                        "nnz": sv.nnz(),
                        "elided": true
                    })
                }
            }
        }
    }

    /// If `bytes` is a sealed crypto-shred `SUBJ` envelope for a subject the
    /// keyring recognizes, return its MCP descriptor (Issue #3359, PR-1b);
    /// otherwise `None` (render as ordinary bytes). An erased subject yields
    /// `{"type":"sealed","erased":true,"subject_id":<id>}`; an active subject
    /// that somehow reached here un-unsealed yields `erased:false` — never the
    /// plaintext and never the raw ciphertext.
    #[cfg(feature = "audit-export")]
    fn sealed_value_descriptor(&self, bytes: &[u8]) -> Option<serde_json::Value> {
        use crate::db::crypto_shred::envelope;
        if !envelope::is_envelope(bytes) {
            return None;
        }
        let header = envelope::parse_header(bytes).ok()?;
        let erased = self.db.crypto_shred.is_erased(&header.subject_id);
        let active = self.db.crypto_shred.is_active(&header.subject_id);
        if !erased && !active {
            // Not a subject we know — treat as ordinary user bytes.
            return None;
        }
        Some(json!({
            "type": "sealed",
            "erased": erased,
            "subject_id": header.subject_id,
        }))
    }

    /// Renders a property-map error.
    ///
    /// A full key interner is `FAILED_PRECONDITION` (see [`Self::db_error`]).
    /// A bad value is `INVALID_ARGUMENT`; [`Self::property_error_parts`] gives
    /// its message and details.
    pub(crate) fn property_map_error(&self, e: crate::core::error::Error) -> ToolError {
        if matches!(
            &e,
            crate::core::error::Error::Storage(
                crate::core::error::StorageError::CapacityExceeded { .. }
            )
        ) {
            return self.db_error(e);
        }
        let (message, details) = Self::property_error_parts(&e);
        self.error_result(
            McpError::new(McpErrorCode::InvalidArgument, message)
                .details(serde_json::Value::Object(details)),
        )
    }

    /// Message and details for a bad property value (Issue #3978).
    ///
    /// An `InvalidProperty` error names its key in the message and in
    /// `details.key`, so the caller can repair the call.
    pub(crate) fn property_error_parts(
        e: &crate::core::error::Error,
    ) -> (String, serde_json::Map<String, serde_json::Value>) {
        let mut details = serde_json::Map::new();
        if let crate::core::error::Error::Storage(
            se @ crate::core::error::StorageError::InvalidProperty { key, .. },
        ) = e
        {
            details.insert("field".to_string(), json!("properties"));
            details.insert("key".to_string(), json!(key));
            (se.to_string(), details)
        } else {
            (format!("Invalid properties: {e}"), details)
        }
    }

    pub(crate) fn parse_timestamp(&self, s: &str) -> Result<Timestamp, String> {
        // Try parsing as ISO 8601 timestamp first
        if let Ok(dt) = s.parse::<DateTime<Utc>>() {
            let micros = dt.timestamp_micros();
            return Ok(Timestamp::from(micros));
        }

        // Also try parsing ISO 8601 without timezone (assume UTC)
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S") {
            let micros = dt.and_utc().timestamp_micros();
            return Ok(Timestamp::from(micros));
        }

        // Fall back to microseconds since epoch
        if let Ok(micros) = s.parse::<i64>() {
            return Ok(Timestamp::from(micros));
        }

        Err(format!(
            "Invalid timestamp format: '{s}'. Expected ISO 8601 (e.g., '2024-01-15T10:00:00Z') or microseconds since epoch."
        ))
    }

    /// Parse an optional timestamp argument, returning a structured INVALID_ARGUMENT error result on a parse failure.
    ///
    /// Collapses the otherwise-duplicated "if present, parse, else None" handling for the
    /// changefeed's optional time bounds.
    fn parse_opt_timestamp(
        &self,
        label: &str,
        value: &Option<String>,
    ) -> ToolResult<Option<Timestamp>> {
        value
            .as_deref()
            .map(|s| self.parse_timestamp(s))
            .transpose()
            .map_err(|e| self.invalid_argument(&format!("Invalid {label}: {e}")))
    }

    /// Parse an optional namespace **write** argument (Issue #3349, PR3a),
    /// returning a structured `INVALID_ARGUMENT` error result on a malformed
    /// name. `None`/absent ⇒ the default namespace (unchanged behavior). A
    /// supplied `"default"` resolves to the default namespace (equivalent to
    /// omitting it).
    fn parse_opt_namespace(
        &self,
        value: &Option<String>,
    ) -> ToolResult<Option<crate::core::namespace::Namespace>> {
        match value.as_deref() {
            None => Ok(None),
            Some(s) => match crate::core::namespace::Namespace::new(s) {
                Ok(ns) => Ok(Some(ns)),
                Err(e) => Err(self.db_error(crate::core::error::Error::Namespace(e))),
            },
        }
    }

    /// Reject an explicit namespace supplied to a **non-create** write
    /// (update / delete — Issue #3349, PR3a): a namespace is immutable after
    /// creation, so supplying one is `INVALID_ARGUMENT`
    /// ([`NamespaceError::Immutable`]) rather than a silent no-op. `None` ⇒ OK.
    fn reject_namespace_on_write_update(&self, value: &Option<String>) -> ToolResult<()> {
        if value.is_some() {
            return Err(self.db_error(crate::core::error::Error::Namespace(
                crate::core::namespace::NamespaceError::Immutable,
            )));
        }
        Ok(())
    }

    /// Parse an optional namespace **read scope** argument (Issue #3349, PR3a).
    ///
    /// Accepts three JSON shapes:
    /// - a **string** namespace name (single-namespace scope), or the special
    ///   selector `"all"` (no filter);
    /// - an **array of string** namespace names (the union scope);
    /// - absent ⇒ `Ok(None)`, meaning "no explicit scope supplied". Each scoped
    ///   read tool resolves this to [`NamespaceScope::default`] — the `default`
    ///   namespace ONLY (isolated-by-default, #3349 FIX2) — via
    ///   `.unwrap_or_default()`, then routes through its `*_scoped` path. This is
    ///   exact back-compat for any pre-namespace database (all data is `default`,
    ///   so an omitted read returns all of it) and only isolates once non-default
    ///   namespaces exist. It is therefore equivalent to an explicit
    ///   `"default"`, and distinct from `"all"` (which imposes no filter). The
    ///   non-scoping tools (`list_edges`/`hybrid_query`/`query`) instead treat an
    ///   omitted/`"all"` scope as a no-op via [`reject_unsupported_scope`].
    ///
    /// An **empty array** is `INVALID_ARGUMENT` (a scope that silently matches
    /// nothing is forbidden). A malformed namespace name is `INVALID_ARGUMENT`
    /// with `details.namespace`. An unknown (unregistered) namespace is not
    /// rejected here — it surfaces as `NOT_FOUND` when the scoped read validates
    /// the scope against the registry (`details.namespace`).
    fn parse_opt_scope(
        &self,
        value: &Option<serde_json::Value>,
    ) -> ToolResult<Option<crate::core::namespace::NamespaceScope>> {
        use crate::core::error::Error;
        use crate::core::namespace::{Namespace, NamespaceScope};
        let Some(value) = value else {
            return Ok(None);
        };
        // An explicit JSON null is treated as "not supplied".
        if value.is_null() {
            return Ok(None);
        }
        let scope = match value {
            serde_json::Value::String(s) if s == "all" => NamespaceScope::All,
            serde_json::Value::String(s) => match Namespace::new(s.as_str()) {
                Ok(ns) => NamespaceScope::Single(ns),
                Err(e) => return Err(self.db_error(Error::Namespace(e))),
            },
            serde_json::Value::Array(arr) => {
                let mut namespaces = Vec::with_capacity(arr.len());
                for el in arr {
                    let Some(name) = el.as_str() else {
                        return Err(
                            self.invalid_argument("namespace scope array elements must be strings")
                        );
                    };
                    match Namespace::new(name) {
                        Ok(ns) => namespaces.push(ns),
                        Err(e) => return Err(self.db_error(Error::Namespace(e))),
                    }
                }
                // Empty list ⇒ INVALID_ARGUMENT (never-silently-match-nothing).
                match NamespaceScope::list(namespaces) {
                    Ok(scope) => scope,
                    Err(e) => return Err(self.db_error(Error::Namespace(e))),
                }
            }
            _ => {
                return Err(self.invalid_argument(
                    "namespace must be a string, an array of strings, or \"all\"",
                ));
            }
        };
        Ok(Some(scope))
    }

    /// For a read tool that does **not** yet support a namespace scope in v1
    /// (`list_edges`, `hybrid_query`, `query`): accept an absent scope or the
    /// no-op `"all"` selector (both leave behavior unchanged), but reject any
    /// narrowing scope with a structured `INVALID_ARGUMENT` — never a silently
    /// unscoped result (never-silently-wrong). A malformed / empty scope still
    /// surfaces its own `parse_opt_scope` error.
    fn reject_unsupported_scope(
        &self,
        value: &Option<serde_json::Value>,
        message: &str,
    ) -> ToolResult<()> {
        match self.parse_opt_scope(value)? {
            None | Some(crate::core::namespace::NamespaceScope::All) => Ok(()),
            Some(_) => Err(self.invalid_argument(message)),
        }
    }

    /// Resolve a pair of independently-optional `as_of_valid_time` /
    /// `as_of_transaction_time` request fields into a single bi-temporal
    /// coordinate, shared by every MCP tool that supports point-in-time
    /// queries (`get_schema`, `traverse`, ...).
    ///
    /// Returns `None` when both fields are absent (current-state / no
    /// temporal filtering). When either field is supplied, the other
    /// defaults to the current time -- e.g. `as_of_valid_time` alone answers
    /// "using everything recorded so far, what was valid at this instant"
    /// (transaction_time defaults to now), matching the Rust API's
    /// `get_node_at_valid_time`/`get_node_at_transaction_time` convenience
    /// methods, which default the unspecified dimension the same way.
    fn resolve_bitemporal_as_of(
        &self,
        as_of_valid_time: &Option<String>,
        as_of_transaction_time: &Option<String>,
    ) -> ToolResult<Option<(Timestamp, Timestamp)>> {
        let valid_time = self.parse_opt_timestamp("as_of_valid_time", as_of_valid_time)?;
        let transaction_time =
            self.parse_opt_timestamp("as_of_transaction_time", as_of_transaction_time)?;
        Ok(match (valid_time, transaction_time) {
            (None, None) => None,
            (vt, tt) => Some((vt.unwrap_or_else(time::now), tt.unwrap_or_else(time::now))),
        })
    }

    /// Validate and convert an optional MCP [`ProvenanceRequest`] into a
    /// core [`Provenance`](crate::core::provenance::Provenance), stamping
    /// the authenticated session principal (Issue #3350).
    ///
    /// Mirrors [`parse_opt_timestamp`](Self::parse_opt_timestamp): returns
    /// `Err(invalid_argument(...))` with a clear message when `confidence` is out
    /// of `[0.0, 1.0]` (Issue #3224), rather than a generic deserialization
    /// error. An entirely empty bundle (all fields omitted) is normalized to
    /// `None` -- never persisted as a fabricated empty object.
    ///
    /// **Principal stamping**: when the session has a verified principal
    /// (see [`session_principal`](Self::session_principal)), its *name* is
    /// recorded as the bundle's `principal` field -- composing with (never
    /// replacing) whatever `source`/`confidence`/`note`/`correlation_id`
    /// the caller supplied. A write with no caller-supplied provenance
    /// still records a principal-only bundle. The principal is
    /// server-stamped from the verified credential; [`ProvenanceRequest`]
    /// deliberately has no `principal` field, so callers cannot forge it.
    /// Anonymous-mode sessions (and the embedded `new()` constructor)
    /// record no principal -- the field is absent, not an empty string.
    pub(crate) fn parse_opt_provenance(
        &self,
        value: Option<crate::mcp::tools::ProvenanceRequest>,
    ) -> ToolResult<Option<Provenance>> {
        let principal = self.session_principal().map(|p| p.name);
        let supplied = match value {
            Some(req) => {
                let provenance = Provenance::from_parts(
                    req.source,
                    req.confidence,
                    req.note,
                    req.correlation_id,
                    None,
                )
                .map_err(|e| {
                    self.invalid_argument(&format!(
                        "Invalid provenance: confidence must be between 0.0 and 1.0 ({e})"
                    ))
                })?;
                // Normalize an all-empty caller bundle away *before*
                // stamping, so "caller sent {}" and "caller sent nothing"
                // behave identically.
                if provenance.is_empty() {
                    None
                } else {
                    Some(provenance)
                }
            }
            None => None,
        };
        Ok(match (supplied, principal) {
            (Some(p), Some(name)) => Some(p.with_principal(name)),
            (Some(p), None) => Some(p),
            // A principal-only bundle cannot fail validation (only
            // `confidence` is validated, and it is unset here); `.ok()`
            // keeps this non-panicking regardless.
            (None, Some(name)) => Provenance::builder().principal(name).build().ok(),
            (None, None) => None,
        })
    }

    /// Parse the optional provenance filter parameters (Issue #3348) off the
    /// raw tool arguments, returning `Ok(None)` when no filter is active
    /// (byte-identical legacy behavior) or a validated [`ProvenanceFilter`].
    ///
    /// Reading straight off the raw `Value` (rather than a typed struct field)
    /// lets the offset path and the snapshot-anchored cursor path (#3360)
    /// share one parser, and keeps the filter available on tools whose cursor
    /// handlers never build the typed request. The four recognized keys are
    /// `provenance_source` (scalar, exact), `provenance_sources` (array,
    /// any-of), `min_confidence` (inclusive lower bound in `[0,1]`), and
    /// `include_unattributed` (bool).
    ///
    /// Invalid values fail closed with a structured `INVALID_ARGUMENT` whose
    /// `details.field` names the offending parameter (AC5) — never a silent
    /// empty result.
    pub(crate) fn parse_provenance_filter(
        &self,
        args: &serde_json::Value,
    ) -> ToolResult<Option<ProvenanceFilter>> {
        let Some(obj) = args.as_object() else {
            return Ok(None);
        };

        // Type-check each key up front so a wrong JSON type is a clear
        // caller-fault error rather than a silently-ignored filter.
        let provenance_source = match obj.get("provenance_source") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(s)) => Some(s.clone()),
            Some(_) => {
                return Err(self.provenance_filter_type_error("provenance_source", "a string"));
            }
        };

        let provenance_sources = match obj.get("provenance_sources") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::Array(arr)) => {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    match item {
                        serde_json::Value::String(s) => out.push(s.clone()),
                        _ => {
                            return Err(self.provenance_filter_type_error(
                                "provenance_sources",
                                "an array of strings",
                            ));
                        }
                    }
                }
                Some(out)
            }
            Some(_) => {
                return Err(
                    self.provenance_filter_type_error("provenance_sources", "an array of strings")
                );
            }
        };

        let min_confidence = match obj.get("min_confidence") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::Number(n)) => match n.as_f64() {
                Some(f) => Some(f),
                None => {
                    return Err(self
                        .provenance_filter_type_error("min_confidence", "a number in [0.0, 1.0]"));
                }
            },
            Some(_) => {
                return Err(
                    self.provenance_filter_type_error("min_confidence", "a number in [0.0, 1.0]")
                );
            }
        };

        let include_unattributed = match obj.get("include_unattributed") {
            None | Some(serde_json::Value::Null) => false,
            Some(serde_json::Value::Bool(b)) => *b,
            Some(_) => {
                return Err(self.provenance_filter_type_error("include_unattributed", "a boolean"));
            }
        };

        ProvenanceFilter::validated(
            provenance_source,
            provenance_sources,
            min_confidence,
            include_unattributed,
        )
        .map_err(|e| {
            self.error_result(
                McpError::new(McpErrorCode::InvalidArgument, e.to_string())
                    .details(json!({ "field": e.field() })),
            )
        })
    }

    /// Structured `INVALID_ARGUMENT` for a wrong-typed provenance-filter
    /// parameter (Issue #3348), naming the field so the caller can repair it.
    fn provenance_filter_type_error(&self, field: &str, expected: &str) -> ToolError {
        self.error_result(
            McpError::new(
                McpErrorCode::InvalidArgument,
                format!("Invalid '{field}': expected {expected}"),
            )
            .details(json!({ "field": field })),
        )
    }

    /// Parse the optional Issue #3372 `fusion_policy` object into a validated
    /// [`FusionPolicy`](crate::db::fusion::FusionPolicy). Returns `Ok(None)`
    /// when the param is absent/null (unchanged behavior). A wrong JSON type or
    /// an invalid weight/parameter maps to `INVALID_ARGUMENT` (#3234,
    /// `retriable:false`) — `FusionPolicyError` is not a `db::Error`, so it is
    /// mapped directly here.
    #[cfg(feature = "semantic-retrieval-fusion")]
    pub(crate) fn parse_fusion_policy(
        &self,
        args: &serde_json::Value,
    ) -> ToolResult<Option<crate::db::fusion::FusionPolicy>> {
        let Some(obj) = args.as_object() else {
            return Ok(None);
        };
        let policy_val = match obj.get("fusion_policy") {
            None | Some(serde_json::Value::Null) => return Ok(None),
            Some(serde_json::Value::Object(m)) => m,
            Some(_) => {
                return Err(self.invalid_argument(
                    "Invalid 'fusion_policy': expected an object with optional numeric weights",
                ));
            }
        };

        // Read an optional finite f64 field, rejecting a wrong JSON type here so
        // the caller gets a field-named INVALID_ARGUMENT rather than a silently
        // ignored setting.
        let read_num = |key: &str| -> ToolResult<Option<f64>> {
            match policy_val.get(key) {
                None | Some(serde_json::Value::Null) => Ok(None),
                Some(serde_json::Value::Number(n)) => Ok(Some(n.as_f64().unwrap_or(f64::NAN))),
                Some(_) => Err(self.invalid_argument(&format!(
                    "Invalid 'fusion_policy.{key}': expected a number"
                ))),
            }
        };

        let mut builder = crate::db::fusion::FusionPolicy::builder();
        if let Some(v) = read_num("w_similarity")? {
            builder = builder.w_similarity(v);
        }
        if let Some(v) = read_num("w_confidence")? {
            builder = builder.w_confidence(v);
        }
        if let Some(v) = read_num("w_recency")? {
            builder = builder.w_recency(v);
        }
        if let Some(v) = read_num("neutral_confidence")? {
            builder = builder.neutral_confidence(v);
        }
        if let Some(v) = read_num("recency_half_life_secs")? {
            builder = builder.recency_half_life_secs(v);
        }

        builder.build().map(Some).map_err(|e| {
            self.error_result(
                McpError::new(McpErrorCode::InvalidArgument, e.to_string())
                    .details(json!({ "param": "fusion_policy" })),
            )
        })
    }

    /// Serialize a [`FusionBreakdown`](crate::db::fusion::FusionBreakdown) into
    /// the per-result `score_breakdown` JSON (Issue #3372).
    #[cfg(feature = "semantic-retrieval-fusion")]
    fn fusion_breakdown_to_json(b: &crate::db::fusion::FusionBreakdown) -> serde_json::Value {
        json!({
            "similarity": b.similarity,
            "confidence": b.confidence,
            "confidence_defaulted": b.confidence_defaulted,
            "recency": b.recency,
            "recency_defaulted": b.recency_defaulted,
            "fused": b.fused,
        })
    }

    /// Parse a single MCP [`LineageRefRequest`] into a core
    /// [`LineageRef`](crate::core::lineage::LineageRef) (Issue #3371).
    ///
    /// Validates `entity_kind` (`"node"`/`"edge"`, case-insensitive) and that
    /// the id and version are in range. Structural validity only — whether the
    /// version actually *exists* is checked by the write path
    /// (`validate_sources`) so a dangling reference becomes a `NOT_FOUND`
    /// rather than an `INVALID_ARGUMENT`.
    fn parse_lineage_ref(
        &self,
        req: &crate::mcp::tools::LineageRefRequest,
    ) -> ToolResult<crate::core::lineage::LineageRef> {
        let version = VersionId::new(req.version)
            .map_err(|e| self.invalid_argument(&format!("Invalid derived_from version: {e}")))?;
        let entity = match req.entity_kind.trim().to_ascii_lowercase().as_str() {
            "node" => crate::core::id::EntityId::Node(NodeId::new(req.id).map_err(|e| {
                self.invalid_argument(&format!("Invalid derived_from node id: {e}"))
            })?),
            "edge" => crate::core::id::EntityId::Edge(EdgeId::new(req.id).map_err(|e| {
                self.invalid_argument(&format!("Invalid derived_from edge id: {e}"))
            })?),
            other => {
                return Err(self.invalid_argument(&format!(
                    "Invalid derived_from entity_kind '{other}': expected 'node' or 'edge'"
                )));
            }
        };
        Ok(crate::core::lineage::LineageRef { entity, version })
    }

    /// Parse the optional `derived_from` list on a write request into core
    /// [`LineageRef`](crate::core::lineage::LineageRef)s (Issue #3371). `None`
    /// or an empty list yields an empty vec (no lineage recorded).
    fn parse_derived_from(
        &self,
        value: &Option<Vec<crate::mcp::tools::LineageRefRequest>>,
    ) -> ToolResult<Vec<crate::core::lineage::LineageRef>> {
        match value {
            None => Ok(Vec::new()),
            Some(list) => list.iter().map(|r| self.parse_lineage_ref(r)).collect(),
        }
    }

    /// Parse an optional transaction time, returning the current time if not specified.
    fn parse_optional_tx_time(&self, tx_time: Option<&str>) -> Result<Timestamp, String> {
        match tx_time {
            Some(tx) => self.parse_timestamp(tx),
            None => Ok(time::now()),
        }
    }

    /// Format transaction time for response, using the constant for current time.
    fn format_tx_time_response(tx_time: Option<String>) -> String {
        tx_time.unwrap_or_else(|| TRANSACTION_TIME_NOW.to_string())
    }

    /// Serialize a timestamp as an RFC 3339 `Z`-suffixed microsecond-precision
    /// JSON string — the interval-bound convention used by retraction
    /// responses (half-open `[start, end)`; `null` would denote an
    /// open-ended bound). Delegates to
    /// [`format_timestamp_rfc3339`](Self::format_timestamp_rfc3339) so all
    /// MCP tools share one formatter.
    fn timestamp_to_rfc3339_micros(ts: Timestamp) -> serde_json::Value {
        json!(Self::format_timestamp_rfc3339(ts))
    }

    /// Format a resolved bi-temporal coordinate as an RFC 3339 UTC string
    /// with microsecond precision and a `Z` suffix (e.g.
    /// `2024-01-15T10:00:00.000000Z`).
    ///
    /// Total: a wallclock value outside chrono's representable range degrades
    /// to the raw microsecond count rather than silently rendering the 1970
    /// epoch.
    pub(super) fn format_timestamp_rfc3339(ts: Timestamp) -> String {
        match DateTime::<Utc>::from_timestamp_micros(ts.wallclock()) {
            Some(dt) => dt.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
            None => ts.wallclock().to_string(),
        }
    }

    fn matches_label(&self, interned: crate::core::InternedString, label: &str) -> bool {
        GLOBAL_INTERNER
            .resolve_with(interned, |s| s == label)
            .unwrap_or(false)
    }

    /// Get the expected dimensions for a vector index property.
    /// Returns None if the index doesn't exist.
    fn get_vector_index_dimensions(&self, property_name: &str) -> Option<usize> {
        self.db
            .list_vector_indexes()
            .into_iter()
            .find(|info| info.property_name == property_name)
            .map(|info| info.dimensions)
    }

    /// Validate embedding dimensions against the expected dimensions for an index.
    fn validate_embedding_dimensions(
        &self,
        embedding: &[f32],
        property_name: &str,
    ) -> Result<(), String> {
        if let Some(expected_dims) = self.get_vector_index_dimensions(property_name)
            && embedding.len() != expected_dims
        {
            return Err(format!(
                "Embedding dimension mismatch: expected {} dimensions for property '{}', got {}",
                expected_dims,
                property_name,
                embedding.len()
            ));
        }
        Ok(())
    }

    pub(crate) fn success_json(&self, value: serde_json::Value) -> CallToolResult {
        CallToolResult::success(vec![ContentBlock::text(
            serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string()),
        )])
    }

    /// [`Self::success_json`] for typed rows: the object `fields`, with `rows`
    /// (a list of rows, or one entity) under `key`.
    ///
    /// The rows are printed from their types, not through a `Value` tree, and
    /// the text is the same (see `page.rs`).
    fn success_page<T: serde::Serialize + ?Sized>(
        &self,
        fields: serde_json::Value,
        key: &'static str,
        rows: &T,
    ) -> ToolResult<CallToolResult> {
        self.success_response(&PageBody::new(fields, key, rows))
    }

    /// Render a structured [`McpError`] as a [`ToolError`] (an error
    /// `CallToolResult`) with the Issue #3234 shape:
    /// `{"error": {"code", "message", "retriable", "details"?}}`.
    pub(crate) fn error_result(&self, err: McpError) -> ToolError {
        Self::error_result_with_top_level(err, serde_json::Map::new())
    }

    /// Like [`error_result`](Self::error_result), but preserving additional
    /// legacy top-level fields alongside the structured `error` object (e.g.
    /// the #3209 DETACH refusal's `connected_edges`), so pre-#3234 consumers
    /// lose nothing.
    pub(crate) fn error_result_with_top_level(
        err: McpError,
        mut top_level: serde_json::Map<String, serde_json::Value>,
    ) -> ToolError {
        top_level.insert("error".to_string(), err.to_json());
        let value = serde_json::Value::Object(top_level);
        // Compact serialization, matching both the pre-#3234 error payloads
        // and the query tool's error path (success payloads stay pretty).
        CallToolResult::error(vec![ContentBlock::text(
            serde_json::to_string(&value).unwrap_or_else(|_| value.to_string()),
        )])
        .into()
    }

    /// Caller-fault error: malformed arguments, bad IDs, unparseable
    /// timestamps, inconsistent parameter combinations. Never retriable.
    pub(crate) fn invalid_argument(&self, msg: &str) -> ToolError {
        self.error_result(McpError::new(McpErrorCode::InvalidArgument, msg))
    }

    /// The request is well-formed but the system is not in the required
    /// state (e.g. a vector index is not enabled). Never retriable as-is.
    fn failed_precondition(&self, msg: &str) -> ToolError {
        self.error_result(McpError::new(McpErrorCode::FailedPrecondition, msg))
    }

    /// Classify an internal database error into the structured MCP shape.
    ///
    /// A `UniqueViolation` additionally carries its constraint metadata under
    /// `error.details` and (for backward compatibility) as legacy top-level
    /// fields, exactly as before #3234.
    fn db_error(&self, e: impl Into<crate::core::error::Error>) -> ToolError {
        let e = e.into();
        if let Some(crate::core::error::ConstraintError::UniqueViolation {
            label,
            property,
            value,
            existing_node_id,
        }) = e.as_constraint()
        {
            let details = json!({
                "label": label,
                "property": property,
                "value": value,
                "existing_node_id": existing_node_id.as_u64()
            });
            let mut top_level = serde_json::Map::new();
            top_level.insert("success".to_string(), json!(false));
            top_level.insert("constraint_violation".to_string(), json!(true));
            top_level.insert("label".to_string(), json!(label));
            top_level.insert("property".to_string(), json!(property));
            top_level.insert("value".to_string(), json!(value));
            top_level.insert(
                "existing_node_id".to_string(),
                json!(existing_node_id.as_u64()),
            );
            return Self::error_result_with_top_level(
                McpError::from_db_error(&e).details(details),
                top_level,
            );
        }
        self.error_result(McpError::from_db_error(&e))
    }

    /// The error for a point-in-time read that failed.
    ///
    /// A NOT_FOUND for an entity that has history elsewhere in time gets the
    /// [`at_time_hint`] recovery hint: the entity exists, where its recorded
    /// time starts, and which history tool lists it. Every other error, and a
    /// NOT_FOUND for an id with no history or outside `scope`, is unchanged.
    fn at_time_error(
        &self,
        err: crate::core::error::Error,
        target: AtTimeTarget,
        scope: &crate::core::namespace::NamespaceScope,
        requested: RequestedTime<'_>,
    ) -> ToolError {
        use crate::core::error::{Error, StorageError};
        let hint = match (&err, target) {
            (Error::Storage(StorageError::NodeNotFound(missing)), AtTimeTarget::Node(id))
                if *missing == id =>
            {
                self.db.get_node_history(id).ok().and_then(|history| {
                    at_time_hint::no_version_at_time(
                        EntityKind::Node,
                        id.as_u64(),
                        &history,
                        scope,
                        requested,
                        Self::format_timestamp_rfc3339,
                    )
                })
            }
            (Error::Storage(StorageError::EdgeNotFound(missing)), AtTimeTarget::Edge(id))
                if *missing == id =>
            {
                self.db.get_edge_history(id).ok().and_then(|history| {
                    at_time_hint::no_version_at_time(
                        EntityKind::Edge,
                        id.as_u64(),
                        &history,
                        scope,
                        requested,
                        Self::format_timestamp_rfc3339,
                    )
                })
            }
            _ => None,
        };
        match hint {
            Some(hint) => self.error_result(hint),
            None => self.db_error(err),
        }
    }

    /// Deserialize a tool's raw JSON arguments into its typed request.
    pub(crate) fn parse_args<R: serde::de::DeserializeOwned>(
        &self,
        args: serde_json::Value,
    ) -> ToolResult<R> {
        serde_json::from_value(args)
            .map_err(|e| self.invalid_argument(&format!("Invalid arguments: {e}")))
    }

    /// Validate a caller-supplied node id.
    ///
    /// An out-of-range id is a caller fault, so the message is the bare
    /// `StorageError` text: `db_error` would wrap it in `Error::Storage` and
    /// prefix "Storage error: ", which clients before #3234 never saw.
    fn node_id_arg(&self, raw: u64) -> ToolResult<NodeId> {
        NodeId::new(raw).map_err(|e| self.invalid_argument(&e.to_string()))
    }

    /// Converts a JSON value for an exact-match property lookup. The tool
    /// refuses a value that does not convert (`INVALID_ARGUMENT`). It never
    /// drops part of the value (Issue #3978).
    fn property_value_arg(&self, value: &serde_json::Value) -> ToolResult<PropertyValue> {
        json_to_property_value(value).map_err(|reason| {
            self.error_result(
                McpError::new(
                    McpErrorCode::InvalidArgument,
                    format!("Unsupported property_value type: {reason}"),
                )
                .details(json!({ "field": "property_value" })),
            )
        })
    }

    /// Validate a caller-supplied edge id (see [`Self::node_id_arg`] for why
    /// the message is the bare `StorageError` text).
    fn edge_id_arg(&self, raw: u64) -> ToolResult<EdgeId> {
        EdgeId::new(raw).map_err(|e| self.invalid_argument(&e.to_string()))
    }

    /// Parse a required timestamp argument; the message is the parser's own.
    fn timestamp_arg(&self, s: &str) -> ToolResult<Timestamp> {
        self.parse_timestamp(s)
            .map_err(|e| self.invalid_argument(&e))
    }

    /// Parse an optional transaction-time argument, defaulting to now.
    fn tx_time_arg(&self, tx_time: Option<&str>) -> ToolResult<Timestamp> {
        self.parse_optional_tx_time(tx_time)
            .map_err(|e| self.invalid_argument(&e))
    }

    /// Validate a caller-supplied version id (see [`Self::node_id_arg`] for
    /// why the message is the bare `StorageError` text).
    fn version_id_arg(&self, raw: u64) -> ToolResult<VersionId> {
        VersionId::new(raw).map_err(|e| self.invalid_argument(&e.to_string()))
    }

    /// Read an edge back after a write and render it with its full vectors.
    fn written_edge_response(&self, edge_id: EdgeId) -> ToolResult<CallToolResult> {
        let edge = self.db.get_edge(edge_id).map_err(|e| self.db_error(e))?;
        self.success_response(&self.edge_to_response(&edge, true, time::now()))
    }

    /// Serialize a typed tool response into a success result.
    ///
    /// `T` must print like its `Value` does: fields in alphabetical order (see
    /// `page.rs`).
    fn success_response<T: serde::Serialize>(&self, response: &T) -> ToolResult<CallToolResult> {
        let text = serde_json::to_string_pretty(response).map_err(|e| {
            self.error_result(McpError::new(
                McpErrorCode::Internal,
                format!("Failed to serialize response: {e}"),
            ))
        })?;
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
    }

    /// Read a node back after a write and render it with its full vectors.
    fn written_node_response(&self, node_id: NodeId) -> ToolResult<CallToolResult> {
        let node = self.db.get_node(node_id).map_err(|e| self.db_error(e))?;
        self.success_response(&self.node_to_response(&node, true, time::now()))
    }

    /// The #3209 refusal to delete or retract a node that still has edges.
    ///
    /// `FAILED_PRECONDITION` with `details.connected_edges`, plus the legacy
    /// top-level fields that clients before #3234 read.
    fn connected_edges_refusal(
        raw_node_id: u64,
        connected_edges: usize,
        message: String,
    ) -> ToolError {
        let mut top_level = serde_json::Map::new();
        top_level.insert("success".to_string(), json!(false));
        top_level.insert("node_id".to_string(), json!(raw_node_id));
        top_level.insert("connected_edges".to_string(), json!(connected_edges));
        top_level.insert("detach_required".to_string(), json!(true));
        Self::error_result_with_top_level(
            McpError::new(McpErrorCode::FailedPrecondition, message).details(json!({
                "node_id": raw_node_id,
                "connected_edges": connected_edges,
                "detach_required": true
            })),
            top_level,
        )
    }

    /// Attach result-completeness signals (Issue #3226) to a bounded read
    /// tool's response object so a single MCP call reveals whether the returned
    /// page is the whole truth.
    ///
    /// - `has_more` is always set: `true` when at least one matching result
    ///   exists beyond the returned page, `false` otherwise.
    /// - `next_offset` (the value to pass as `offset` for the next page) is set
    ///   only when `has_more` is `true`; it is omitted otherwise.
    /// - `total_matching` is set only when a matching total is cheaply known;
    ///   it is omitted (never faked) when computing it would require an
    ///   expensive full scan.
    ///
    /// `consumed` is the number of underlying candidates the page advanced
    /// past -- i.e. the requested page window (e.g. `limit` or `k`), NOT the
    /// number of items actually returned in the body. These differ when an
    /// id resolved from an index (property lookup, vector search) turns out
    /// to be a since-deleted node and is dropped: the page still consumed a
    /// full window of candidates, so `next_offset` must advance by the window
    /// size, not the smaller returned count, or the next call would re-skip
    /// into already-consumed candidates and duplicate a row across pages.
    fn attach_completeness(
        value: &mut serde_json::Value,
        offset: usize,
        consumed: usize,
        has_more: bool,
        total_matching: Option<usize>,
    ) {
        if let Some(obj) = value.as_object_mut() {
            obj.insert("has_more".to_string(), json!(has_more));
            if has_more {
                obj.insert(
                    "next_offset".to_string(),
                    json!(offset.saturating_add(consumed)),
                );
            }
            if let Some(total) = total_matching {
                obj.insert("total_matching".to_string(), json!(total));
            }
        }
    }

    // ========================================================================
    // Snapshot-anchored cursor continuation (Issue #3360)
    // ========================================================================

    /// Whether the raw arguments opt into cursor paging -- either a `cursor`
    /// continuation token, or `use_cursor: true` or `parallel` on the first call.
    /// The cursor parameters are additive and read directly off the arguments so the
    /// per-tool request structs (and their many struct-literal call sites)
    /// stay unchanged.
    fn cursor_requested(args: &serde_json::Value) -> bool {
        args.get("cursor").and_then(|v| v.as_str()).is_some()
            || args.get("use_cursor").and_then(|v| v.as_bool()) == Some(true)
            || args.get("parallel").is_some_and(|v| !v.is_null())
    }

    /// Whether the raw arguments carry any (non-null) Issue #3348 provenance
    /// filter parameter. Used to fail closed when a filter is combined with a
    /// path that does not yet honor it (v1: cursor paging), rather than
    /// silently returning unfiltered results.
    fn has_provenance_filter_args(args: &serde_json::Value) -> bool {
        let Some(obj) = args.as_object() else {
            return false;
        };
        ["provenance_source", "provenance_sources", "min_confidence"]
            .iter()
            .any(|k| matches!(obj.get(*k), Some(v) if !v.is_null()))
    }

    /// Fail-closed error for combining a provenance filter with cursor paging
    /// (Issue #3348 v1): the snapshot-anchored cursor token does not yet carry
    /// the filter, so rather than silently ignore it, reject with guidance to
    /// use offset paging.
    fn provenance_filter_cursor_unsupported(&self) -> ToolError {
        self.error_result(
            McpError::new(
                McpErrorCode::InvalidArgument,
                "A provenance filter is not supported together with cursor paging \
                 (use_cursor/cursor) in this version; use offset paging (limit/offset) \
                 to combine provenance filtering with pagination.",
            )
            .details(json!({ "field": "cursor" })),
        )
    }

    /// Read an optional non-empty string argument.
    fn arg_str(args: &serde_json::Value, key: &str) -> Option<String> {
        args.get(key).and_then(|v| v.as_str()).map(str::to_string)
    }

    /// Read the optional boolean `include_vectors` off raw cursor arguments.
    fn arg_include_vectors(args: &serde_json::Value) -> bool {
        args.get("include_vectors")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    /// Read an optional non-null JSON argument (e.g. a `property_value` that
    /// may be a string, number, or bool).
    fn arg_value(args: &serde_json::Value, key: &str) -> Option<serde_json::Value> {
        match args.get(key) {
            None | Some(serde_json::Value::Null) => None,
            Some(v) => Some(v.clone()),
        }
    }

    /// Read and clamp the per-page `limit`, matching the bounded read tools'
    /// convention (default 100, at least 1, capped at `MAX_RESULT_LIMIT`).
    fn arg_limit(args: &serde_json::Value) -> usize {
        args.get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_RESULT_LIMIT)
            .clamp(1, MAX_RESULT_LIMIT)
    }

    /// Emit one snapshot-anchored keyset page of a node scan (shared by
    /// `list_nodes` and `find_nodes_at_time` in cursor mode).
    ///
    /// `found` holds the matches from `page.first_id()` on, sorted by id and
    /// read at `page.snapshot`. The first page reads every candidate up to the
    /// cap, to report `total_matching`. A later page starts at its first id and
    /// stops when it is full, so its cost does not depend on its depth. When
    /// matches or candidates remain, the response carries a `cursor` with the
    /// same `snapshot`. The union of all pages is the full result at that one
    /// bi-temporal moment.
    ///
    /// A page that reaches the candidate cap before it is full ends there and
    /// still carries a cursor, so it can have fewer than `limit` rows.
    fn emit_node_cursor_page(
        &self,
        mut page: CursorPage<'_>,
        filters: serde_json::Value,
        found: crate::db::ops::NodesPage,
        now: Timestamp,
    ) -> ToolResult<CallToolResult> {
        let mut nodes = found.nodes;
        let (total_matching, sampled) = page
            .total
            .unwrap_or((nodes.len(), found.resume_from.is_some()));
        page.total = Some((total_matching, sampled));
        let done_with = if nodes.len() > page.limit {
            nodes.truncate(page.limit);
            nodes.last().map(|n| n.id.as_u64())
        } else {
            found.resume_from.map(|id| id.saturating_sub(1))
        };
        let has_more = done_with.is_some();

        let responses: Vec<NodeResponse> = nodes
            .iter()
            .map(|n| self.node_to_response(n, page.include_vectors, now))
            .collect();

        let mut obj = serde_json::Map::new();
        obj.insert("count".to_string(), json!(responses.len()));
        obj.insert("total_matching".to_string(), json!(total_matching));
        obj.insert("sampled".to_string(), json!(sampled));
        obj.insert("has_more".to_string(), json!(has_more));
        // Disclose the pinned snapshot so the caller can see exactly which
        // bi-temporal moment the whole scan is answering at.
        Self::insert_cursor_snapshot(&mut obj, page.snapshot);
        obj.insert("paging".to_string(), json!("cursor"));

        if let Some(done_with) = done_with {
            // A token budget that cuts the page replaces the cursor (see
            // `resume.rs`).
            page.parent_cid = self.attach_cursor(&mut obj, &page, &filters, |payload| {
                payload.after = Some(done_with);
            })?;
        } else {
            self.cursors.finish(&page.parent_cid);
        }

        let ids = nodes.iter().map(|n| n.id.as_u64()).collect();
        let positions = Self::cursor_positions(&page, filters, CursorRows::Ids(ids));
        self.positioned_page(obj, "nodes", &responses, &positions)
    }

    /// The coordinate a cursor scan is pinned to: the caller's `as_of` point,
    /// or now without one. A transaction time ahead of now is lowered to it
    /// (see [`TemporalContext::snapshot_point`]).
    fn cursor_snapshot(
        &self,
        as_of: Option<(Timestamp, Timestamp)>,
    ) -> ToolResult<(Timestamp, Timestamp)> {
        let now = self.db.stable_now().map_err(|e| self.db_error(e))?;
        Ok(as_of
            .and_then(|(vt, tt)| TemporalContext::as_of(vt, tt).snapshot_point(now))
            .unwrap_or(now))
    }

    /// Insert the `snapshot_valid_time` / `snapshot_transaction_time` pair a
    /// cursor page answers at.
    fn insert_cursor_snapshot(
        obj: &mut serde_json::Map<String, serde_json::Value>,
        snapshot: (Timestamp, Timestamp),
    ) {
        obj.insert(
            "snapshot_valid_time".to_string(),
            json!(Self::format_timestamp_rfc3339(snapshot.0)),
        );
        obj.insert(
            "snapshot_transaction_time".to_string(),
            json!(Self::format_timestamp_rfc3339(snapshot.1)),
        );
    }

    /// Issue the continuation cursor for `page` and insert it, with its TTL,
    /// into the response. `position` sets where the next page resumes
    /// (`after` for a keyset scan, `off` for traverse). Returns the cursor id
    /// of the scan.
    fn attach_cursor(
        &self,
        obj: &mut serde_json::Map<String, serde_json::Value>,
        page: &CursorPage<'_>,
        filters: &serde_json::Value,
        position: impl FnOnce(&mut CursorPayload),
    ) -> ToolResult<String> {
        let mut payload = Self::cursor_payload(page, filters.clone());
        position(&mut payload);
        let (token, cid) = self
            .cursors
            .issue(payload)
            .map_err(|e| self.error_result(e))?;
        obj.insert("cursor".to_string(), json!(token));
        obj.insert(
            "cursor_ttl_seconds".to_string(),
            json!(self.cursors.ttl().as_secs()),
        );
        Ok(cid)
    }

    /// The payload of a cursor on `page`'s scan. The caller sets its position.
    fn cursor_payload(page: &CursorPage<'_>, filters: serde_json::Value) -> CursorPayload {
        let mut payload = CursorPayload::seed(page.tool, page.snapshot, page.limit, filters);
        payload.cid = page.parent_cid.clone();
        payload.total = page.total;
        payload.until = page.until;
        payload
    }

    /// The positions of a cursor page's rows, for a token budget that cuts it
    /// (Issue #4164).
    fn cursor_positions(
        page: &CursorPage<'_>,
        filters: serde_json::Value,
        rows: CursorRows,
    ) -> PagePositions {
        let mut start = Self::cursor_payload(page, filters);
        start.after = page.after;
        PagePositions::Cursor {
            start: Box::new(start),
            rows,
        }
    }

    /// [`Self::success_page`] with the scan position of each row.
    fn positioned_page<T: serde::Serialize + ?Sized>(
        &self,
        fields: serde_json::Map<String, serde_json::Value>,
        key: &'static str,
        rows: &T,
        positions: &PagePositions,
    ) -> ToolResult<CallToolResult> {
        let mut result = self.success_page(serde_json::Value::Object(fields), key, rows)?;
        positions.attach_to(&mut result);
        Ok(result)
    }

    /// [`Self::success_page`] for an offset page that starts at `offset` and
    /// may have dropped rows after its window was taken. `offsets` are the
    /// scan offsets of the rows it kept (Issue #4164).
    fn success_offset_page<T: serde::Serialize>(
        &self,
        fields: serde_json::Value,
        key: &'static str,
        rows: &[T],
        offset: usize,
        offsets: Vec<u64>,
    ) -> ToolResult<CallToolResult> {
        let mut result = self.success_page(fields, key, rows)?;
        // Without a gap before the last row, row `n` is at `offset + n`, which
        // is what the shaper assumes.
        if offsets
            .last()
            .is_some_and(|&last| last >= (offset + rows.len()) as u64)
        {
            PagePositions::Offsets(offsets).attach_to(&mut result);
        }
        Ok(result)
    }

    /// Decode a continuation token bound to `tool` into the page it resumes
    /// (the token's filters are returned alongside for the caller to read).
    fn resume_cursor<'a>(
        &self,
        tool: &'a str,
        token: &str,
    ) -> ToolResult<(CursorPage<'a>, CursorPayload)> {
        let payload = self
            .cursors
            .decode(token, tool)
            .map_err(|e| self.error_result(e))?;
        let page = CursorPage {
            tool,
            snapshot: payload.snapshot().map_err(|e| self.error_result(e))?,
            after: payload.after,
            until: payload.until,
            total: payload.total,
            limit: payload.limit,
            include_vectors: payload.filters["include_vectors"]
                .as_bool()
                .unwrap_or(false),
            parent_cid: payload.cid.clone(),
        };
        Ok((page, payload))
    }

    /// Resume a `list_nodes` / `find_nodes_at_time` keyset scan from its
    /// token: everything discriminating is baked into the token.
    fn resume_node_cursor(
        &self,
        tool: &str,
        token: &str,
        now: Timestamp,
    ) -> ToolResult<CallToolResult> {
        let (page, payload) = self.resume_cursor(tool, token)?;
        let filters = payload.filters;
        let label = filters["label"].as_str().unwrap_or("").to_string();
        let property_key = filters["property_key"].as_str().map(str::to_string);
        let property_value = match &filters["property_value"] {
            serde_json::Value::Null => None,
            v => Some(v.clone()),
        };
        let found = self.fetch_node_page(&label, &property_key, &property_value, &page)?;
        self.emit_node_cursor_page(page, filters, found, now)
    }

    /// Fetch the matches of one node-scan page, applying the same optional
    /// exact-property filter `list_nodes` / `find_nodes_at_time` support.
    /// Returns a structured error result on a bad property value.
    fn fetch_node_page(
        &self,
        label: &str,
        property_key: &Option<String>,
        property_value: &Option<serde_json::Value>,
        page: &CursorPage<'_>,
    ) -> ToolResult<crate::db::ops::NodesPage> {
        let value = match (property_key, property_value) {
            (Some(_), Some(value)) => Some(self.property_value_arg(value)?),
            _ => None,
        };
        let filter = property_key.as_deref().zip(value.as_ref());
        let (vt, tt) = page.snapshot;
        self.db
            .find_nodes_page_at(label, filter, vt, tt, page.ids(), page.wanted())
            .map_err(|e| self.db_error(e))
    }

    /// Build the opaque `filters` blob embedded in a node-scan cursor so a
    /// continuation reconstructs the exact same query with no extra params.
    fn node_scan_filters(
        label: &str,
        property_key: &Option<String>,
        property_value: &Option<serde_json::Value>,
        include_vectors: bool,
    ) -> serde_json::Value {
        json!({
            "label": label,
            "property_key": property_key,
            "property_value": property_value,
            "include_vectors": include_vectors,
        })
    }

    /// Emit one snapshot-anchored keyset page over a node's adjacency (shared
    /// by `get_outgoing_edges` / `get_incoming_edges` in cursor mode), ordered
    /// by edge id. The adjacency is read as of the pinned snapshot via the
    /// bi-temporal `get_*_edges_at_time` path, so paging is consistent under
    /// concurrent writes exactly like the node scans. The first page resolves
    /// every edge, to report `total_matching`. A later page resolves only the
    /// edges it returns, and one more.
    fn emit_adjacency_cursor_page(
        &self,
        mut page: CursorPage<'_>,
        node_id: NodeId,
        incoming: bool,
        label: Option<&str>,
        now: Timestamp,
    ) -> ToolResult<CallToolResult> {
        let (vt, tt) = page.snapshot;
        let mut edge_ids = if incoming {
            self.db.get_incoming_edges_at_time(node_id, vt, tt)
        } else {
            self.db.get_outgoing_edges_at_time(node_id, vt, tt)
        };

        edge_ids.retain(|id| id.as_u64() >= page.first_id());
        edge_ids.sort_unstable();
        edge_ids.dedup();

        let mut edges: Vec<crate::core::Edge> = edge_ids
            .into_iter()
            .filter_map(|eid| self.get_edge_maybe_at(eid, Some((vt, tt))).ok())
            .filter(|e| label.is_none_or(|l| self.matches_label(e.label, l)))
            .take(page.wanted())
            .collect();
        let (total_matching, _) = page.total.unwrap_or((edges.len(), false));
        page.total = Some((total_matching, false));
        let has_more = edges.len() > page.limit;
        edges.truncate(page.limit);
        let last_id = edges.last().map(|e| e.id.as_u64());

        let responses: Vec<EdgeResponse> = edges
            .iter()
            .map(|e| self.edge_to_response(e, page.include_vectors, now))
            .collect();

        let mut obj = serde_json::Map::new();
        obj.insert("count".to_string(), json!(responses.len()));
        obj.insert("total_matching".to_string(), json!(total_matching));
        obj.insert("has_more".to_string(), json!(has_more));
        Self::insert_cursor_snapshot(&mut obj, page.snapshot);
        obj.insert("paging".to_string(), json!("cursor"));

        let filters = json!({
            "node_id": node_id.as_u64(),
            "label": label,
            "incoming": incoming,
            "include_vectors": page.include_vectors,
        });
        if has_more && let Some(last_id) = last_id {
            // A token budget that cuts the page replaces the cursor (see
            // `resume.rs`).
            page.parent_cid = self.attach_cursor(&mut obj, &page, &filters, |payload| {
                payload.after = Some(last_id);
            })?;
        } else {
            self.cursors.finish(&page.parent_cid);
        }

        let ids = edges.iter().map(|e| e.id.as_u64()).collect();
        let positions = Self::cursor_positions(&page, filters, CursorRows::Ids(ids));
        self.positioned_page(obj, "edges", &responses, &positions)
    }

    /// Cursor-mode dispatch shared by `get_outgoing_edges` /
    /// `get_incoming_edges` (Issue #3360). `incoming` selects the direction and
    /// the tool name the cursor is bound to.
    fn run_adjacency_cursor(
        &self,
        tool: &str,
        incoming: bool,
        args: &serde_json::Value,
    ) -> ToolResult<CallToolResult> {
        let now = time::now();

        if let Some(token) = args.get("cursor").and_then(|v| v.as_str()) {
            let (page, payload) = self.resume_cursor(tool, token)?;
            let node_id = self.node_id_arg(payload.filters["node_id"].as_u64().unwrap_or(0))?;
            let label = payload.filters["label"].as_str();
            return self.emit_adjacency_cursor_page(page, node_id, incoming, label, now);
        }

        let node_id =
            self.node_id_arg(args.get("node_id").and_then(|v| v.as_u64()).unwrap_or(0))?;
        let label = Self::arg_str(args, "label");
        let page = CursorPage::first(tool, args, self.cursor_snapshot(None)?);
        self.emit_adjacency_cursor_page(page, node_id, incoming, label.as_deref(), now)
    }

    // ========================================================================
    // Tool Implementations
    // ========================================================================

    fn handle_get_node(&self, args: serde_json::Value) -> CallToolResult {
        let run = || {
            // Issue #3348: the provenance filter is read off the raw args; it
            // is not a field of the typed request.
            let filter = self.parse_provenance_filter(&args)?;
            self.run_get_node(self.parse_args(args)?, filter.as_ref())
        };
        run().into_call_result()
    }

    fn run_get_node(
        &self,
        req: GetNodeRequest,
        prov_filter: Option<&ProvenanceFilter>,
    ) -> ToolResult<CallToolResult> {
        let node_id = self.node_id_arg(req.node_id)?;

        // Issue #3349: a namespace scope narrows visibility (an out-of-scope
        // node is reported NOT_FOUND, indistinguishable from missing). Omitted ⇒
        // the `default` namespace only (isolated-by-default, #3349 FIX2), routed
        // through the scoped read; `all` imposes no filter (byte-identical
        // unscoped fast path). For a pre-namespace database (all data is
        // `default`) an omitted read still returns all of it.
        let scope = self.parse_opt_scope(&req.namespace)?.unwrap_or_default();
        let node = match &scope {
            crate::core::namespace::NamespaceScope::All => self.db.get_node(node_id),
            scope => self.db.get_node_scoped(node_id, scope),
        }
        .map_err(|e| self.db_error(e))?;

        let response =
            self.node_to_response(&node, req.include_vectors.unwrap_or(false), time::now());
        // Issue #3348: when a provenance filter is supplied, a node that
        // exists but does not satisfy it is not in the filtered view. Surface
        // an honest, non-retriable NOT_FOUND (never a fabricated node), naming
        // the constraint via details.
        if let Some(filter) = prov_filter
            && !filter.matches(response.provenance.as_ref())
        {
            return Err(self.error_result(
                McpError::new(
                    McpErrorCode::NotFound,
                    format!(
                        "Node {} exists but does not satisfy the provenance filter",
                        node_id.as_u64()
                    ),
                )
                .details(json!({
                    "node_id": node_id.as_u64(),
                    "reason": "provenance_filter_excluded"
                })),
            ));
        }
        self.success_response(&response)
    }

    fn handle_create_node(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_create_node(req))
            .into_call_result()
    }

    fn run_create_node(&self, req: CreateNodeRequest) -> ToolResult<CallToolResult> {
        let properties = match &req.properties {
            Some(p) => json_to_property_map(p).map_err(|e| self.property_map_error(e))?,
            None => PropertyMap::default(),
        };
        let valid_from = self.parse_opt_timestamp("valid_time", &req.valid_time)?;
        let provenance = self.parse_opt_provenance(req.provenance)?;
        let derived_from = self.parse_derived_from(&req.derived_from)?;
        let namespace = self.parse_opt_namespace(&req.namespace)?;

        let mut options = crate::api::transaction::WriteRequestOptions::new();
        if let Some(valid_from) = valid_from {
            options = options.with_valid_from(valid_from);
        }
        if let Some(provenance) = provenance {
            options = options.with_provenance(provenance);
        }
        if let Some(ns) = namespace.clone() {
            options = options.with_namespace(ns);
        }

        let node_id = if derived_from.is_empty() {
            self.db
                .create_node_with_options(&req.label, properties, options)
        } else {
            self.db
                .create_node_with_options_and_lineage(
                    &req.label,
                    properties,
                    options,
                    &derived_from,
                )
                .map(|(node_id, _version)| node_id)
        }
        .map_err(|e| self.db_error(e))?;

        // Auto-register the (non-default) namespace only AFTER a successful
        // commit, mirroring `create_node_in_namespace` (a failed write must not
        // leave a durable phantom namespace).
        if let Some(ns) = &namespace {
            self.db
                .register_namespace_on_write(ns)
                .map_err(|e| self.db_error(e))?;
        }

        self.written_node_response(node_id)
    }

    fn handle_update_node(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_update_node(req))
            .into_call_result()
    }

    fn run_update_node(&self, req: UpdateNodeRequest) -> ToolResult<CallToolResult> {
        let node_id = self.node_id_arg(req.node_id)?;

        // A namespace is immutable after creation (Issue #3349): supplying one
        // on an update is INVALID_ARGUMENT, never a silent no-op.
        self.reject_namespace_on_write_update(&req.namespace)?;

        let properties =
            json_to_property_map(&req.properties).map_err(|e| self.property_map_error(e))?;
        let valid_from = self.parse_opt_timestamp("valid_time", &req.valid_time)?;
        let provenance = self.parse_opt_provenance(req.provenance)?;
        let derived_from = self.parse_derived_from(&req.derived_from)?;

        let mut options = crate::api::transaction::WriteRequestOptions::new();
        if let Some(valid_from) = valid_from {
            options = options.with_valid_from(valid_from);
        }
        if let Some(provenance) = provenance {
            options = options.with_provenance(provenance);
        }

        if derived_from.is_empty() {
            self.db
                .update_node_with_options(node_id, properties, options)
        } else {
            self.db
                .update_node_with_options_and_lineage(node_id, properties, options, &derived_from)
                .map(|_version| ())
        }
        .map_err(|e| self.db_error(e))?;

        self.written_node_response(node_id)
    }

    fn handle_delete_node(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_delete_node(req))
            .into_call_result()
    }

    fn run_delete_node(&self, req: DeleteNodeRequest) -> ToolResult<CallToolResult> {
        let node_id = self.node_id_arg(req.node_id)?;

        // A namespace is immutable after creation (Issue #3349): supplying one
        // on a delete is INVALID_ARGUMENT, never a silent no-op.
        self.reject_namespace_on_write_update(&req.namespace)?;

        let detach = req.detach.unwrap_or(false);
        let valid_from = self.parse_opt_timestamp("valid_time", &req.valid_time)?;

        if detach && valid_from.is_some() {
            return Err(self.invalid_argument(
                "valid_time is not supported together with detach:true; cascade delete does \
                     not support backdating. Delete the connected edges individually with \
                     valid_time, or omit valid_time to cascade-delete at now.",
            ));
        }

        // Issue #3427: stamp the authenticated session principal onto the
        // tombstone version's provenance. These destructive tools take NO
        // caller-supplied provenance (pass `None`), so the bundle is
        // principal-only and unforgeable from request fields — the principal
        // is server-derived by `parse_opt_provenance`, never read from the
        // request JSON. Anonymous sessions yield `None` (no principal field).
        let provenance = self.parse_opt_provenance(None)?;
        let mut options = crate::api::transaction::WriteRequestOptions::new();
        if let Some(valid_from) = valid_from {
            options = options.with_valid_from(valid_from);
        }
        if let Some(provenance) = provenance {
            options = options.with_provenance(provenance);
        }

        // Perform the connected-edge check and the deletion inside a single write
        // transaction so they observe the same storage state. Splitting the count
        // into a separate transaction (or doing it before opening one) leaves a
        // check-then-act gap in which a concurrent writer could add an edge after
        // the count but before the delete, silently orphaning it. Keeping both in
        // one closure removes that cross-transaction gap (Issue #3209).
        enum Outcome {
            Refused { connected_edges: usize },
            Deleted { edges_removed: usize },
        }

        let outcome = self
            .db
            .write(|tx| -> crate::core::error::Result<Outcome> {
                // `count_connected_edges` reads the same `current` storage the
                // transaction's edge traversal uses, and also verifies the node
                // exists (errors propagate via `?`).
                let connected_edges = self.db.count_connected_edges(node_id)?;

                // Refuse-by-default: never report a bare success while silently
                // orphaning edges. The caller must opt into destruction via `detach`.
                if connected_edges > 0 && !detach {
                    return Ok(Outcome::Refused { connected_edges });
                }

                if detach {
                    // Cascade-equivalent delete: remove the node and all connected
                    // edges, reporting exactly how many edges were removed. The
                    // options (principal provenance) stamp every co-deleted edge
                    // tombstone too, not just the node (Issue #3427).
                    tx.delete_node_cascade_with_options(node_id, options.clone())?;
                    Ok(Outcome::Deleted {
                        edges_removed: connected_edges,
                    })
                } else {
                    // No connected edges: a plain delete cannot orphan anything.
                    // `options` carries the backdated valid_from (if any) and the
                    // acting principal's provenance (Issue #3427).
                    tx.delete_node_with_options(node_id, options.clone())?;
                    Ok(Outcome::Deleted { edges_removed: 0 })
                }
            })
            .map_err(|e| self.db_error(e))?;

        match outcome {
            Outcome::Refused { connected_edges } => Err(Self::connected_edges_refusal(
                req.node_id,
                connected_edges,
                format!(
                    "Node {} has {} connected edge(s); refusing to delete. \
                     Pass `detach: true` to delete the node and its connected edges, \
                     or remove the edges first.",
                    req.node_id, connected_edges
                ),
            )),
            Outcome::Deleted { edges_removed } => Ok(self.success_json(json!({
                "success": true,
                "deleted_node_id": req.node_id,
                "detached": detach,
                "edges_removed": edges_removed
            }))),
        }
    }

    fn handle_retract_node(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_retract_node(req))
            .into_call_result()
    }

    fn run_retract_node(&self, req: RetractNodeRequest) -> ToolResult<CallToolResult> {
        let node_id = self.node_id_arg(req.node_id)?;
        let detach = req.detach.unwrap_or(false);

        // Matching the #3221 convention: valid_time defaults to now.
        let valid_to = self
            .parse_opt_timestamp("valid_time", &req.valid_time)?
            .unwrap_or_else(time::now);

        // Issue #3427: principal-only, unforgeable provenance (see
        // run_delete_node) stamped onto the retraction version — and onto
        // every co-retracted edge in the detach branch below.
        let provenance = self.parse_opt_provenance(None)?;

        // Perform the connected-edge check and the retraction inside a single
        // write transaction so they observe the same storage state — no
        // check-then-act gap for a concurrent writer to slip an edge into
        // (same rationale as run_delete_node, Issue #3209).
        enum Outcome {
            Refused { connected_edges: usize },
            Retracted(crate::api::transaction::RetractionResult),
        }

        let outcome = self
            .db
            .write(|tx| -> crate::core::error::Result<Outcome> {
                use crate::api::transaction::ReadOps;

                // The connected-edge contract only applies to a currently-present
                // node; an already-retracted node short-circuits below to the
                // idempotent result (and a nonexistent one to NOT_FOUND). All
                // reads go through the transaction itself (buffer-aware,
                // snapshot-isolated) rather than back through `self.db`.
                if tx.get_node(node_id).is_ok() {
                    // Enumerate DISTINCT connected edges once — the refusal
                    // count and the detach co-retraction share the same
                    // sort/dedup list, so `connected_edges` always equals what
                    // `detach: true` would retract (a self-loop appears in both
                    // adjacency directions but is one edge).
                    let mut edge_ids = tx.get_outgoing_edges(node_id)?;
                    edge_ids.extend(tx.get_incoming_edges(node_id)?);
                    edge_ids.sort_unstable();
                    edge_ids.dedup();
                    let connected_edges = edge_ids.len();

                    // Refuse-by-default: never report a bare success that leaves
                    // edges pointing at a retracted node. The caller must opt
                    // into co-retraction via `detach`.
                    if connected_edges > 0 && !detach {
                        return Ok(Outcome::Refused { connected_edges });
                    }

                    if detach && connected_edges > 0 {
                        // Co-retract every connected edge at the same valid time,
                        // stamping the SAME acting principal onto each edge's
                        // retraction version as the node's (Issue #3427).
                        let mut edges_retracted = 0;
                        for edge_id in edge_ids {
                            let edge_result = tx.retract_edge_with_provenance(
                                edge_id,
                                valid_to,
                                provenance.clone(),
                            )?;
                            if !edge_result.already_retracted {
                                edges_retracted += 1;
                            }
                        }

                        let mut result =
                            tx.retract_node_with_provenance(node_id, valid_to, provenance.clone())?;
                        result.edges_retracted = edges_retracted;
                        return Ok(Outcome::Retracted(result));
                    }
                }

                Ok(Outcome::Retracted(tx.retract_node_with_provenance(
                    node_id,
                    valid_to,
                    provenance.clone(),
                )?))
            })
            .map_err(|e| self.db_error(e))?;

        match outcome {
            Outcome::Refused { connected_edges } => Err(Self::connected_edges_refusal(
                req.node_id,
                connected_edges,
                format!(
                    "Node {} has {} connected edge(s); refusing to retract. \
                     Pass `detach: true` to retract the node and its connected edges \
                     at the same valid time, or retract the edges first.",
                    req.node_id, connected_edges
                ),
            )),
            Outcome::Retracted(result) => Ok(self.success_json(json!({
                "success": true,
                "node_id": req.node_id,
                "retracted": true,
                "already_retracted": result.already_retracted,
                "valid_from": Self::timestamp_to_rfc3339_micros(result.valid_from),
                "valid_to": Self::timestamp_to_rfc3339_micros(result.valid_to),
                "edges_retracted": result.edges_retracted
            }))),
        }
    }

    fn handle_retract_edge(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_retract_edge(req))
            .into_call_result()
    }

    fn run_retract_edge(&self, req: RetractEdgeRequest) -> ToolResult<CallToolResult> {
        let edge_id = self.edge_id_arg(req.edge_id)?;

        // Matching the #3221 convention: valid_time defaults to now.
        let valid_to = self
            .parse_opt_timestamp("valid_time", &req.valid_time)?
            .unwrap_or_else(time::now);

        // Issue #3427: principal-only, unforgeable provenance (see
        // run_delete_node) stamped onto the retraction version.
        let provenance = self.parse_opt_provenance(None)?;

        let result = self
            .db
            .retract_edge_with_provenance(edge_id, valid_to, provenance)
            .map_err(|e| self.db_error(e))?;
        Ok(self.success_json(json!({
            "success": true,
            "edge_id": req.edge_id,
            "retracted": true,
            "already_retracted": result.already_retracted,
            "valid_from": Self::timestamp_to_rfc3339_micros(result.valid_from),
            "valid_to": Self::timestamp_to_rfc3339_micros(result.valid_to)
        })))
    }

    /// Map a [`CryptoShredError`] to the MCP #3234 error envelope via its stable
    /// `.code()` (Issue #3359, Slice 4b).
    ///
    /// `CryptoShredError` is NOT a `crate::core::error::Error` variant, so
    /// routing it through [`Self::db_error`] would collapse `INVALID_ARGUMENT` /
    /// `CONFLICT` to `INTERNAL` (its `From<..> for Error` only preserves
    /// `FAILED_PRECONDITION`). We map directly instead. Its `Display` never
    /// contains key bytes or plaintext (guaranteed by the error type), so the
    /// message is safe to surface verbatim.
    fn crypto_shred_error(&self, e: crate::db::CryptoShredError) -> ToolError {
        let code = match e.code() {
            "INVALID_ARGUMENT" => McpErrorCode::InvalidArgument,
            "FAILED_PRECONDITION" => McpErrorCode::FailedPrecondition,
            "CONFLICT" => McpErrorCode::Conflict,
            "NOT_FOUND" => McpErrorCode::NotFound,
            _ => McpErrorCode::Internal,
        };
        self.error_result(McpError::new(code, e.to_string()).retriable(e.retriable()))
    }

    /// ADMIN. Designate a GDPR erasure subject over one or more targets
    /// (Issue #3359, Slice 4b).
    fn handle_designate_subject(&self, args: serde_json::Value) -> CallToolResult {
        let run = || {
            // DoS guard: reject an over-cap `targets` array up front, on the
            // RAW JSON value BEFORE `serde_json::from_value` deserializes /
            // allocates the typed Vec, mirroring the `apply_batch` cap (limit
            // echoed per the #3226 convention).
            if let Some(arr) = args.get("targets").and_then(|t| t.as_array()) {
                self.check_designate_targets(arr.len())?;
            }
            self.run_designate_subject(self.parse_args(args)?)
        };
        run().into_call_result()
    }

    /// Refuse a `designate_subject` call with more than
    /// `max_designate_targets` targets.
    fn check_designate_targets(&self, submitted: usize) -> ToolResult<()> {
        if submitted <= self.max_designate_targets {
            return Ok(());
        }
        Err(self.error_result(
            McpError::new(
                McpErrorCode::InvalidArgument,
                format!(
                    "designate targets length {submitted} exceeds maximum of {}",
                    self.max_designate_targets
                ),
            )
            .details(json!({
                "limit": self.max_designate_targets,
                "submitted": submitted,
            })),
        ))
    }

    fn run_designate_subject(&self, req: DesignateSubjectRequest) -> ToolResult<CallToolResult> {
        use crate::db::DesignationTarget;

        // The typed wrapper skips the raw-JSON guard in `handle_*`, so the cap
        // is checked again here.
        self.check_designate_targets(req.targets.len())?;

        let targets = req
            .targets
            .into_iter()
            .map(|t| {
                let keys = t.keys.filter(|k| !k.is_empty());
                match (t.entity_kind.as_str(), keys) {
                    ("node", None) => Ok(DesignationTarget::WholeNode(t.id)),
                    ("node", Some(keys)) => Ok(DesignationTarget::NodeProperties(t.id, keys)),
                    ("edge", None) => Ok(DesignationTarget::WholeEdge(t.id)),
                    ("edge", Some(keys)) => Ok(DesignationTarget::EdgeProperties(t.id, keys)),
                    (other, _) => Err(self.invalid_argument(&format!(
                        "invalid entity_kind '{other}' (expected 'node' or 'edge')"
                    ))),
                }
            })
            .collect::<ToolResult<Vec<_>>>()?;

        let count = targets.len();
        self.db
            .designate_subject(req.subject_id.clone(), targets)
            .map_err(|e| self.crypto_shred_error(e))?;
        Ok(self.success_json(json!({
            "success": true,
            "subject_id": req.subject_id,
            "targets_designated": count,
        })))
    }

    /// ADMIN. Irreversibly erase a designated subject and return a signed
    /// erasure attestation (Issue #3359, Slice 4b). The response carries only
    /// the subject id, entity count, timestamp, and signature/pubkey hex —
    /// never key material or plaintext.
    fn handle_erase_subject(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_erase_subject(req))
            .into_call_result()
    }

    fn run_erase_subject(&self, req: EraseSubjectRequest) -> ToolResult<CallToolResult> {
        let att = self
            .db
            .erase_subject(req.subject_id)
            .map_err(|e| self.crypto_shred_error(e))?;
        let timestamp = Self::format_timestamp_rfc3339(Timestamp::from(att.timestamp_micros));
        Ok(self.success_json(json!({
            "success": true,
            "subject_id": att.subject_id,
            "entity_count": att.entity_count,
            "timestamp": timestamp,
            "timestamp_micros": att.timestamp_micros,
            "signature": crate::core::hex::encode(&att.signature),
            "signature_scheme": att.scheme.id(),
            "signer_public_key": att.signer_public_key.to_hex(),
        })))
    }

    fn handle_delete_node_cascade(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_delete_node_cascade(req))
            .into_call_result()
    }

    fn run_delete_node_cascade(&self, req: DeleteNodeCascadeRequest) -> ToolResult<CallToolResult> {
        let node_id = self.node_id_arg(req.node_id)?;

        // Issue #3427: principal-only, unforgeable provenance (see
        // run_delete_node) stamped onto the node's tombstone AND every
        // co-deleted edge's tombstone.
        let provenance = self.parse_opt_provenance(None)?;
        let mut options = crate::api::transaction::WriteRequestOptions::new();
        if let Some(provenance) = provenance {
            options = options.with_provenance(provenance);
        }

        self.db
            .write(|tx| tx.delete_node_cascade_with_options(node_id, options.clone()))
            .map_err(|e| self.db_error(e))?;
        Ok(self.success_json(json!({
            "success": true,
            "deleted_node_id": req.node_id,
            "cascade": true
        })))
    }

    /// Cursor-mode `list_nodes` (Issue #3360): snapshot-anchored keyset paging.
    ///
    /// The scan is pinned to the transaction time captured on the first page
    /// and every page is reconstructed as of that coordinate via the same
    /// point-in-time machinery `find_nodes_at_time` uses, so concurrent writes
    /// after the anchor are invisible: the union of all pages equals exactly a
    /// single unbounded `list_nodes` at the anchor moment. Requires `label`
    /// (an unlabeled list has no enumerable, ordered candidate set).
    fn run_list_nodes_cursor(&self, args: &serde_json::Value) -> ToolResult<CallToolResult> {
        let now = time::now();

        // Resume path: everything discriminating is baked into the token.
        if let Some(token) = args.get("cursor").and_then(|v| v.as_str()) {
            return self.resume_node_cursor("list_nodes", token, now);
        }

        // First page: validate and pin the snapshot at "now".
        let property_key = Self::arg_str(args, "property_key");
        let property_value = Self::arg_value(args, "property_value");
        if property_key.is_some() != property_value.is_some() {
            return Err(self.invalid_argument(
                "Both 'property_key' and 'property_value' are required together",
            ));
        }
        let Some(label) = Self::arg_str(args, "label") else {
            return Err(self.invalid_argument(
                "Cursor paging requires 'label' (an unlabeled node list has no ordered, \
                     enumerable candidate set to page over).",
            ));
        };
        self.first_node_cursor_page(
            CursorPage::first("list_nodes", args, self.cursor_snapshot(None)?),
            self.arg_parallel(args)?,
            &label,
            &property_key,
            &property_value,
            now,
        )
    }

    /// The first page of a `list_nodes` / `find_nodes_at_time` keyset scan,
    /// pinned at `page.snapshot`, or its cursors when it is `parallel`.
    fn first_node_cursor_page(
        &self,
        page: CursorPage<'_>,
        parallel: Option<usize>,
        label: &str,
        property_key: &Option<String>,
        property_value: &Option<serde_json::Value>,
        now: Timestamp,
    ) -> ToolResult<CallToolResult> {
        let filters =
            Self::node_scan_filters(label, property_key, property_value, page.include_vectors);
        if let Some(parts) = parallel {
            // A bad value must fail here, not on every cursor.
            if let Some(value) = property_value {
                self.property_value_arg(value)?;
            }
            let ranges = self.db.split_node_ids(parts);
            let mut obj = self.open_parallel_cursors(page, &filters, ranges)?;
            obj.insert("count".to_string(), json!(0));
            return self.success_page(serde_json::Value::Object(obj), "nodes", &json!([]));
        }
        let found = self.fetch_node_page(label, property_key, property_value, &page)?;
        self.emit_node_cursor_page(page, filters, found, now)
    }

    fn handle_list_nodes(&self, args: serde_json::Value) -> CallToolResult {
        // Snapshot-anchored cursor paging (Issue #3360) is a distinct path
        // from the legacy offset paging below, which stays unchanged for
        // backward compatibility. The cursor parameters are additive and read
        // straight off the raw arguments (the request structs stay unchanged).
        if Self::cursor_requested(&args) {
            // Issue #3348: fail closed rather than silently ignore a filter
            // the cursor path does not yet honor.
            if Self::has_provenance_filter_args(&args) {
                return self.provenance_filter_cursor_unsupported().into();
            }
            // Issue #3349: a narrowing namespace scope does not yet compose with
            // the #3360 cursor path — fail closed rather than page an unscoped
            // scan under a scope the caller asked for.
            if let Err(result) = self.reject_unsupported_scope(
                &args.get("namespace").cloned(),
                "namespace scope does not compose with cursor paging (use_cursor) in v1; page the \
                 scoped scan with offset/limit instead, or \"all\".",
            ) {
                return result.into();
            }
            return self.run_list_nodes_cursor(&args).into_call_result();
        }

        // Issue #3348: parse the optional provenance filter before consuming
        // the raw args into the typed request.
        let run = || {
            let filter = self.parse_provenance_filter(&args)?;
            self.run_list_nodes(self.parse_args(args)?, filter.as_ref())
        };
        run().into_call_result()
    }

    /// Offset-paged `list_nodes` on a typed request (the cursor path is
    /// dispatched by [`Self::handle_list_nodes`] before this runs).
    fn run_list_nodes(
        &self,
        req: ListNodesRequest,
        prov_filter: Option<&crate::core::ProvenanceFilter>,
    ) -> ToolResult<CallToolResult> {
        // Apply resource limits. A page must be able to carry a continuation
        // cursor, so the limit is at least 1 (limit:0 would otherwise report
        // has_more:true with next_offset==offset, a non-progressing page that
        // traps a paginating caller in an infinite loop).
        let limit = req
            .limit
            .unwrap_or(DEFAULT_RESULT_LIMIT)
            .clamp(1, MAX_RESULT_LIMIT);
        let offset = req.offset.unwrap_or(0).min(MAX_PAGINATION_OFFSET);

        // Validate property filter: both key and value are required together with label
        if req.property_key.is_some() != req.property_value.is_some() {
            return Err(self.invalid_argument(
                "Both 'property_key' and 'property_value' are required together",
            ));
        }
        if req.property_key.is_some() && req.label.is_none() {
            return Err(
                self.invalid_argument("Property filtering requires 'label' to be specified")
            );
        }

        // Issue #3349 (FIX2): an omitted scope resolves to the `default`
        // namespace only (isolated-by-default) and routes through the scoped
        // membership index, exactly like an explicit narrowing scope. For a
        // pre-namespace database (all data is `default`) this still returns all
        // of it. Only the `all` selector falls through to the full-featured
        // unscoped path below (byte-identical to the current unscoped behavior).
        let scope = self.parse_opt_scope(&req.namespace)?.unwrap_or_default();
        if !matches!(scope, crate::core::namespace::NamespaceScope::All) {
            return self.run_list_nodes_scoped(&req, &scope, prov_filter);
        }

        // One request-scoped wallclock for every entity in the response
        // (Issue #3391).
        let now = time::now();

        // Property-based lookup: label + property_key + property_value
        if let (Some(label), Some(prop_key), Some(prop_val)) =
            (&req.label, &req.property_key, &req.property_value)
        {
            let property_value = self.property_value_arg(prop_val)?;

            let node_ids = self
                .db
                .find_nodes_by_property(label, prop_key, &property_value);

            // The full matching id list is already materialized, so the total
            // is cheap to report and `has_more` is exact.
            let total_matching = node_ids.len();
            let include_vectors = req.include_vectors.unwrap_or(false);
            let mut nodes = Vec::with_capacity(limit);
            let mut offsets = Vec::with_capacity(limit);
            for (at, node_id) in node_ids.into_iter().enumerate().skip(offset).take(limit) {
                if let Ok(node) = self.db.get_node(node_id) {
                    let resp = self.node_to_response(&node, include_vectors, now);
                    // Issue #3348: the provenance filter is applied per-page.
                    // Non-matching rows are dropped from this page while
                    // `offset`/`next_offset` still advance over the unfiltered
                    // candidate window, so paging stays gap-free/dup-free (a
                    // page may therefore hold fewer than `limit` rows).
                    if prov_filter.is_none_or(|f| f.matches(resp.provenance.as_ref())) {
                        offsets.push(at as u64);
                        nodes.push(resp);
                    }
                }
            }

            // `has_more`/`next_offset` are derived from the requested window
            // (`limit`) against `total_matching`, not from `nodes.len()`: a
            // stale property-index entry pointing at a since-deleted node is
            // still one of the `limit` ids this page consumed, so basing
            // `next_offset` on the (possibly smaller) resolved count would
            // re-skip into already-consumed ids and duplicate a row on the
            // next page.
            let has_more = offset.saturating_add(limit) < total_matching;
            let mut response = json!({
                "count": nodes.len(),
                "offset": offset,
                "limit": limit
            });
            // With a provenance filter active, `total_matching` would be the
            // *unfiltered* candidate count and therefore misleading, so it is
            // omitted; `has_more` still carries the completeness signal.
            let reported_total = if prov_filter.is_some() {
                None
            } else {
                Some(total_matching)
            };
            Self::attach_completeness(&mut response, offset, limit, has_more, reported_total);
            return self.success_offset_page(response, "nodes", &nodes, offset, offsets);
        }

        // Without a label filter, we cannot efficiently list all nodes.
        // Return a helpful message.
        let Some(label) = &req.label else {
            let mut response = json!({
                "message": "Use 'label' filter to list nodes by type, or use 'count_nodes' for total count",
                "total_count": self.db.node_count(),
                "nodes": [],
                "count": 0,
                "offset": offset,
                "limit": limit
            });
            Self::attach_completeness(&mut response, offset, 0, false, None);
            return Ok(self.success_json(response));
        };

        // Label-only scan.
        //
        // Note: We fetch offset+limit rows then skip offset. We fetch one
        // extra row (offset+limit+1) purely to detect whether more matching
        // nodes exist beyond this page (`has_more`) without paying for a
        // full-scan count. Offset is capped to prevent excessive memory use.
        let results = crate::query::QueryBuilder::new()
            .scan_label(label)
            .limit(limit + offset + 1)
            .execute(&self.db)
            .map_err(|e| self.db_error(e))?;

        // Use iterator-based approach to avoid allocating full Vec
        let include_vectors = req.include_vectors.unwrap_or(false);
        let mut nodes = Vec::with_capacity(limit);
        let mut offsets = Vec::with_capacity(limit);
        let mut skipped = 0;
        let mut has_more = false;

        // `page_window` counts rows consumed from the unfiltered scan for this
        // page (so `next_offset` advances correctly even when the provenance
        // filter drops some of them).
        let mut page_window = 0usize;
        for row_result in results {
            let row = row_result.map_err(|e| self.db_error(e))?;
            if skipped < offset {
                skipped += 1;
                continue;
            }
            if let EntityResult::Node(node) = row.entity {
                if page_window >= limit {
                    // The extra (offset+limit+1)th matching row proves more
                    // results remain.
                    has_more = true;
                    break;
                }
                let at = offset + page_window;
                page_window += 1;
                let resp = self.node_to_response(&node, include_vectors, now);
                // Issue #3348: per-page provenance filter.
                if prov_filter.is_none_or(|f| f.matches(resp.provenance.as_ref())) {
                    offsets.push(at as u64);
                    nodes.push(resp);
                }
            }
        }

        // A label scan cannot cheaply know the matching total (that needs a
        // full scan), so `total_matching` is omitted; `has_more` alone carries
        // the completeness signal. `next_offset` advances by the unfiltered
        // `page_window`, not `nodes.len()`, so a provenance-filtered page never
        // re-skips or duplicates rows on the next page.
        let mut response = json!({
            "count": nodes.len(),
            "offset": offset,
            "limit": limit
        });
        Self::attach_completeness(&mut response, offset, page_window, has_more, None);
        self.success_offset_page(response, "nodes", &nodes, offset, offsets)
    }

    /// Namespace-scoped `list_nodes` page (Issue #3349): candidates come from
    /// the membership or label index (not a full scan), filtered to the given
    /// (narrowing) `scope`, then offset/limit-paginated and rendered exactly
    /// like the unscoped path (temporal bounds, vector elision, first-class
    /// `namespace` field, provenance filter). Unlike the unscoped path this does
    /// not compose with the #3360 cursor or #3353 token-budget shaping in v1
    /// (offset paging applies).
    fn run_list_nodes_scoped(
        &self,
        req: &ListNodesRequest,
        scope: &crate::core::namespace::NamespaceScope,
        prov_filter: Option<&crate::core::ProvenanceFilter>,
    ) -> ToolResult<CallToolResult> {
        let limit = req
            .limit
            .unwrap_or(DEFAULT_RESULT_LIMIT)
            .clamp(1, MAX_RESULT_LIMIT);
        let offset = req.offset.unwrap_or(0).min(MAX_PAGINATION_OFFSET);
        let include_vectors = req.include_vectors.unwrap_or(false);
        let now = time::now();

        // No label filter: reproduce the unscoped path's guidance response
        // exactly (byte-identical back-compat for an omitted/default-scope read —
        // #3349 FIX2). The unscoped path declines to enumerate every node without
        // a label; we mirror that, reporting the **in-scope** node count as
        // `total_count` (for a pre-namespace / `default`-only database this
        // equals `node_count()`, so the response is byte-identical). `list_nodes_
        // scoped` also validates the scope, so an unknown namespace still surfaces
        // as NOT_FOUND(details.namespace) here.
        if req.label.is_none() && req.property_key.is_none() {
            let total = self
                .db
                .list_nodes_scoped(None, scope)
                .map_err(|e| self.db_error(e))?
                .len();
            let mut response = json!({
                "message": "Use 'label' filter to list nodes by type, or use 'count_nodes' for total count",
                "total_count": total,
                "nodes": [],
                "count": 0,
                "offset": offset,
                "limit": limit
            });
            Self::attach_completeness(&mut response, offset, 0, false, None);
            return Ok(self.success_json(response));
        }

        // Resolve the candidate id set within scope (validates the scope against
        // the registry — an unknown namespace ⇒ NOT_FOUND(details.namespace)).
        let node_ids = if let (Some(label), Some(prop_key), Some(prop_val)) =
            (&req.label, &req.property_key, &req.property_value)
        {
            let property_value = self.property_value_arg(prop_val)?;
            self.db
                .find_nodes_by_property_scoped(label, prop_key, &property_value, scope)
        } else {
            self.db.list_nodes_scoped(req.label.as_deref(), scope)
        }
        .map_err(|e| self.db_error(e))?;

        let total_matching = node_ids.len();
        let page_rows = limit.min(total_matching.saturating_sub(offset));
        let mut nodes = Vec::with_capacity(page_rows);
        let mut offsets = Vec::with_capacity(page_rows);
        for (at, node_id) in node_ids.into_iter().enumerate().skip(offset).take(limit) {
            if let Ok(node) = self.db.get_node(node_id) {
                let resp = self.node_to_response(&node, include_vectors, now);
                if prov_filter.is_none_or(|f| f.matches(resp.provenance.as_ref())) {
                    offsets.push(at as u64);
                    nodes.push(resp);
                }
            }
        }

        let has_more = offset.saturating_add(limit) < total_matching;
        let mut response = json!({
            "count": nodes.len(),
            "offset": offset,
            "limit": limit,
        });
        // Match the unscoped path's total-reporting exactly (byte-identical
        // back-compat for an omitted/default-scope read — #3349 FIX2): a
        // property lookup reports the materialized `total_matching` (as the
        // unscoped property path does), while a label-only / no-filter scan
        // omits it (as the unscoped label-only path does). A provenance filter
        // makes the materialized total the *unfiltered* candidate count, so it
        // is likewise omitted. `has_more` always carries the completeness signal.
        let reported_total = if prov_filter.is_some() || req.property_key.is_none() {
            None
        } else {
            Some(total_matching)
        };
        Self::attach_completeness(&mut response, offset, limit, has_more, reported_total);
        self.success_offset_page(response, "nodes", &nodes, offset, offsets)
    }

    fn handle_count_nodes(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_count_nodes(req))
            .into_call_result()
    }

    fn run_count_nodes(&self, req: CountNodesRequest) -> ToolResult<CallToolResult> {
        let Some(label) = &req.label else {
            return Ok(self.success_json(json!({"count": self.db.node_count()})));
        };
        // Use QueryBuilder to count by label efficiently without collecting all rows
        let mut results = crate::query::QueryBuilder::new()
            .scan_label(label)
            .execute(&self.db)
            .map_err(|e| {
                self.error_result(McpError::from_db_error(&e).with_message(format!(
                    "Error executing count query for label '{label}': {e}"
                )))
            })?;
        // Count without allocating a Vec.
        let count = results
            .try_fold(0usize, |acc, row| row.map(|_| acc + 1))
            .map_err(|e| {
                self.error_result(
                    McpError::from_db_error(&e)
                        .with_message(format!("Error counting nodes with label '{label}': {e}")),
                )
            })?;
        Ok(self.success_json(json!({"count": count, "label": label})))
    }

    // ────────────────────────────────────────────────────────────────────────
    // Namespace management (Issue #3349, PR3b)
    // ────────────────────────────────────────────────────────────────────────

    /// Render a namespace's metadata (without counts) as a JSON object:
    /// `{name, description, created_at}` (created_at RFC 3339).
    fn namespace_info_json(info: &crate::db::NamespaceInfo) -> serde_json::Value {
        json!({
            "name": info.name,
            "description": info.description,
            "created_at": time::to_iso8601(info.created_at),
        })
    }

    /// Look up the current-state `(node_count, edge_count)` for a namespace name
    /// from the O(1) membership-index-backed [`AletheiaDB::namespace_counts`]
    /// snapshot. Missing (a registered-but-unpopulated namespace not folded into
    /// the counts snapshot) defaults to `(0, 0)`.
    fn namespace_counts_for(counts: &[crate::db::NamespaceCount], name: &str) -> (usize, usize) {
        counts
            .iter()
            .find(|c| c.name == name)
            .map_or((0, 0), |c| (c.node_count, c.edge_count))
    }

    fn handle_create_namespace(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_create_namespace(req))
            .into_call_result()
    }

    fn run_create_namespace(&self, req: CreateNamespaceRequest) -> ToolResult<CallToolResult> {
        let info = self
            .db
            .create_namespace(&req.name, req.description)
            .map_err(|e| self.db_error(e))?;
        Ok(self.success_json(Self::namespace_info_json(&info)))
    }

    fn handle_list_namespaces(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .map(|req| self.run_list_namespaces(req))
            .into_call_result()
    }

    fn run_list_namespaces(&self, _req: ListNamespacesRequest) -> CallToolResult {
        let counts = self.db.namespace_counts();
        let namespaces: Vec<serde_json::Value> = self
            .db
            .list_namespaces()
            .iter()
            .map(|info| Self::namespace_json_with_counts(&counts, info))
            .collect();
        let count = namespaces.len();
        self.success_json(json!({ "namespaces": namespaces, "count": count }))
    }

    /// A namespace's `{name, description, created_at}` plus its
    /// `node_count` / `edge_count`.
    fn namespace_json_with_counts(
        counts: &[crate::db::NamespaceCount],
        info: &crate::db::NamespaceInfo,
    ) -> serde_json::Value {
        let (node_count, edge_count) = Self::namespace_counts_for(counts, &info.name);
        let mut obj = Self::namespace_info_json(info);
        if let Some(map) = obj.as_object_mut() {
            map.insert("node_count".to_string(), json!(node_count));
            map.insert("edge_count".to_string(), json!(edge_count));
        }
        obj
    }

    fn handle_describe_namespace(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_describe_namespace(req))
            .into_call_result()
    }

    fn run_describe_namespace(&self, req: DescribeNamespaceRequest) -> ToolResult<CallToolResult> {
        let info = self
            .db
            .get_namespace(&req.name)
            .map_err(|e| self.db_error(e))?;
        let counts = self.db.namespace_counts();
        Ok(self.success_json(Self::namespace_json_with_counts(&counts, &info)))
    }

    fn handle_get_edge(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_get_edge(req))
            .into_call_result()
    }

    fn run_get_edge(&self, req: GetEdgeRequest) -> ToolResult<CallToolResult> {
        let edge_id = self.edge_id_arg(req.edge_id)?;

        // Issue #3349: a namespace scope narrows visibility. Omitted ⇒ the
        // `default` namespace only (isolated-by-default, #3349 FIX2); `all`
        // imposes no filter (unscoped fast path).
        let scope = self.parse_opt_scope(&req.namespace)?.unwrap_or_default();
        let edge = match &scope {
            crate::core::namespace::NamespaceScope::All => self.db.get_edge(edge_id),
            scope => self.db.get_edge_scoped(edge_id, scope),
        }
        .map_err(|e| self.db_error(e))?;

        self.success_response(&self.edge_to_response(
            &edge,
            req.include_vectors.unwrap_or(false),
            time::now(),
        ))
    }

    fn handle_create_edge(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_create_edge(req))
            .into_call_result()
    }

    fn run_create_edge(&self, req: CreateEdgeRequest) -> ToolResult<CallToolResult> {
        let source_id = NodeId::new(req.source_id)
            .map_err(|e| self.invalid_argument(&format!("Invalid source_id: {e}")))?;
        let target_id = NodeId::new(req.target_id)
            .map_err(|e| self.invalid_argument(&format!("Invalid target_id: {e}")))?;

        let properties = match &req.properties {
            Some(p) => json_to_property_map(p).map_err(|e| self.property_map_error(e))?,
            None => PropertyMap::default(),
        };
        let valid_from = self.parse_opt_timestamp("valid_time", &req.valid_time)?;
        let provenance = self.parse_opt_provenance(req.provenance)?;
        let derived_from = self.parse_derived_from(&req.derived_from)?;
        let namespace = self.parse_opt_namespace(&req.namespace)?;

        let mut options = crate::api::transaction::WriteRequestOptions::new();
        if let Some(valid_from) = valid_from {
            options = options.with_valid_from(valid_from);
        }
        if let Some(provenance) = provenance {
            options = options.with_provenance(provenance);
        }
        if let Some(ns) = namespace.clone() {
            options = options.with_namespace(ns);
        }

        let edge_id = if derived_from.is_empty() {
            self.db
                .create_edge_with_options(source_id, target_id, &req.label, properties, options)
        } else {
            self.db
                .create_edge_with_options_and_lineage(
                    source_id,
                    target_id,
                    &req.label,
                    properties,
                    options,
                    &derived_from,
                )
                .map(|(edge_id, _version)| edge_id)
        }
        .map_err(|e| self.db_error(e))?;

        // Auto-register the (non-default) namespace only AFTER a successful
        // commit (see run_create_node).
        if let Some(ns) = &namespace {
            self.db
                .register_namespace_on_write(ns)
                .map_err(|e| self.db_error(e))?;
        }

        self.written_edge_response(edge_id)
    }

    fn handle_update_edge(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_update_edge(req))
            .into_call_result()
    }

    fn run_update_edge(&self, req: UpdateEdgeRequest) -> ToolResult<CallToolResult> {
        let edge_id = self.edge_id_arg(req.edge_id)?;

        // A namespace is immutable after creation (Issue #3349): supplying one
        // on an update is INVALID_ARGUMENT, never a silent no-op.
        self.reject_namespace_on_write_update(&req.namespace)?;

        let properties =
            json_to_property_map(&req.properties).map_err(|e| self.property_map_error(e))?;
        let valid_from = self.parse_opt_timestamp("valid_time", &req.valid_time)?;
        let provenance = self.parse_opt_provenance(req.provenance)?;
        let derived_from = self.parse_derived_from(&req.derived_from)?;

        let mut options = crate::api::transaction::WriteRequestOptions::new();
        if let Some(valid_from) = valid_from {
            options = options.with_valid_from(valid_from);
        }
        if let Some(provenance) = provenance {
            options = options.with_provenance(provenance);
        }

        if derived_from.is_empty() {
            self.db
                .update_edge_with_options(edge_id, properties, options)
        } else {
            self.db
                .update_edge_with_options_and_lineage(edge_id, properties, options, &derived_from)
                .map(|_version| ())
        }
        .map_err(|e| self.db_error(e))?;

        self.written_edge_response(edge_id)
    }

    fn handle_delete_edge(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_delete_edge(req))
            .into_call_result()
    }

    fn run_delete_edge(&self, req: DeleteEdgeRequest) -> ToolResult<CallToolResult> {
        let edge_id = self.edge_id_arg(req.edge_id)?;

        // A namespace is immutable after creation (Issue #3349): supplying one
        // on a delete is INVALID_ARGUMENT, never a silent no-op.
        self.reject_namespace_on_write_update(&req.namespace)?;

        let valid_from = self.parse_opt_timestamp("valid_time", &req.valid_time)?;

        // Issue #3427: principal-only, unforgeable provenance (see
        // run_delete_node) stamped onto the tombstone version.
        let provenance = self.parse_opt_provenance(None)?;
        let mut options = crate::api::transaction::WriteRequestOptions::new();
        if let Some(valid_from) = valid_from {
            options = options.with_valid_from(valid_from);
        }
        if let Some(provenance) = provenance {
            options = options.with_provenance(provenance);
        }

        self.db
            .write(|tx| tx.delete_edge_with_options(edge_id, options.clone()))
            .map_err(|e| self.db_error(e))?;
        Ok(self.success_json(json!({
            "success": true,
            "deleted_edge_id": req.edge_id
        })))
    }

    fn handle_list_edges(&self, args: serde_json::Value) -> CallToolResult {
        // Cursor paging (Issue #3360) is not supported here: `list_edges` does
        // not enumerate edges (there is no global edge scan). Rather than
        // silently ignore the flag, direct the caller to the cursor-paged
        // adjacency tools. (No-silent-fallback culture.)
        if Self::cursor_requested(&args) {
            return self.error_result(
                McpError::new(
                    McpErrorCode::InvalidArgument,
                    "list_edges does not enumerate edges and is not cursorable. Use \
                     get_outgoing_edges or get_incoming_edges from a known node -- both support \
                     snapshot-anchored cursor paging (use_cursor / cursor).",
                )
                .details(json!({ "cursorable_alternatives": ["get_outgoing_edges", "get_incoming_edges"] })),
            ).into();
        }
        let run = || {
            // The scope is checked before the arguments are parsed, so a
            // narrowing scope is reported even when other fields are malformed.
            self.reject_list_edges_scope(&args.get("namespace").cloned())?;
            self.run_list_edges(self.parse_args(args)?)
        };
        run().into_call_result()
    }

    /// Issue #3349: list_edges does not enumerate edges by namespace in v1;
    /// a narrowing scope is INVALID_ARGUMENT (never silently unscoped).
    fn reject_list_edges_scope(&self, namespace: &Option<serde_json::Value>) -> ToolResult<()> {
        self.reject_unsupported_scope(
            namespace,
            "list_edges does not enumerate edges by namespace in v1; a namespace scope is not \
             supported here. Use the scoped adjacency/traversal reads instead, or \"all\".",
        )
    }

    fn run_list_edges(&self, req: ListEdgesRequest) -> ToolResult<CallToolResult> {
        self.reject_list_edges_scope(&req.namespace)?;

        // Apply resource limits
        let limit = req
            .limit
            .unwrap_or(DEFAULT_RESULT_LIMIT)
            .min(MAX_RESULT_LIMIT);
        let offset = req.offset.unwrap_or(0);

        // Edges cannot be efficiently listed without knowing source/target nodes.
        // Provide helpful guidance to use get_outgoing_edges or get_incoming_edges.
        let mut response = json!({
            "message": "Use 'get_outgoing_edges' or 'get_incoming_edges' from a known node to list edges",
            "total_count": self.db.edge_count(),
            "edges": [],
            "count": 0,
            "offset": offset,
            "limit": limit,
            "label_filter": req.label
        });
        Self::attach_completeness(&mut response, offset, 0, false, None);
        Ok(self.success_json(response))
    }

    fn handle_count_edges(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_count_edges(req))
            .into_call_result()
    }

    fn run_count_edges(&self, req: CountEdgesRequest) -> ToolResult<CallToolResult> {
        // Counting by label is not efficiently supported without iterating
        // all edges, so only the total count is offered.
        Ok(if req.label.is_some() {
            self.success_json(json!({
                "message": "Counting edges by label is not supported. Use total_count instead.",
                "total_count": self.db.edge_count(),
                "count": null
            }))
        } else {
            self.success_json(json!({"count": self.db.edge_count()}))
        })
    }

    fn handle_get_outgoing_edges(&self, args: serde_json::Value) -> CallToolResult {
        // Snapshot-anchored cursor paging (Issue #3360); the full-adjacency
        // path below is unchanged for backward compatibility.
        if Self::cursor_requested(&args) {
            if Self::has_provenance_filter_args(&args) {
                return self.provenance_filter_cursor_unsupported().into();
            }
            return self
                .reject_parallel("get_outgoing_edges", &args)
                .and_then(|()| self.run_adjacency_cursor("get_outgoing_edges", false, &args))
                .into_call_result();
        }
        let run = || {
            // Issue #3348: the provenance filter is read off the raw args; it
            // is not a field of the typed request.
            let filter = self.parse_provenance_filter(&args)?;
            self.run_get_outgoing_edges(self.parse_args(args)?, filter.as_ref())
        };
        run().into_call_result()
    }

    fn run_get_outgoing_edges(
        &self,
        req: GetOutgoingEdgesRequest,
        prov_filter: Option<&ProvenanceFilter>,
    ) -> ToolResult<CallToolResult> {
        let node_id = self.node_id_arg(req.node_id)?;
        let edge_ids = if let Some(label) = &req.label {
            self.db.get_outgoing_edges_with_label(node_id, label)
        } else {
            self.db.get_outgoing_edges(node_id)
        };
        let edges = edge_ids
            .into_iter()
            .filter_map(|eid| self.db.get_edge(eid).ok());
        self.adjacency_response(edges, req.include_vectors, prov_filter)
    }

    fn handle_get_incoming_edges(&self, args: serde_json::Value) -> CallToolResult {
        // Snapshot-anchored cursor paging (Issue #3360); the full-adjacency
        // path below is unchanged for backward compatibility.
        if Self::cursor_requested(&args) {
            if Self::has_provenance_filter_args(&args) {
                return self.provenance_filter_cursor_unsupported().into();
            }
            return self
                .reject_parallel("get_incoming_edges", &args)
                .and_then(|()| self.run_adjacency_cursor("get_incoming_edges", true, &args))
                .into_call_result();
        }
        let run = || {
            // Issue #3348: the provenance filter is read off the raw args; it
            // is not a field of the typed request.
            let filter = self.parse_provenance_filter(&args)?;
            self.run_get_incoming_edges(self.parse_args(args)?, filter.as_ref())
        };
        run().into_call_result()
    }

    fn run_get_incoming_edges(
        &self,
        req: GetIncomingEdgesRequest,
        prov_filter: Option<&ProvenanceFilter>,
    ) -> ToolResult<CallToolResult> {
        let node_id = self.node_id_arg(req.node_id)?;
        let edges = self
            .db
            .get_incoming_edges(node_id)
            .into_iter()
            .filter_map(|eid| self.db.get_edge(eid).ok())
            .filter(|e| {
                req.label
                    .as_ref()
                    .is_none_or(|l| self.matches_label(e.label, l))
            });
        self.adjacency_response(edges, req.include_vectors, prov_filter)
    }

    /// Render a node's complete adjacency, keeping only edges whose
    /// per-version provenance passes the optional filter (Issue #3348).
    ///
    /// There is no limit or offset, so the result is never truncated:
    /// `has_more` is false and `total_matching` equals the count.
    fn adjacency_response(
        &self,
        edges: impl Iterator<Item = crate::core::Edge>,
        include_vectors: Option<bool>,
        prov_filter: Option<&ProvenanceFilter>,
    ) -> ToolResult<CallToolResult> {
        let include_vectors = include_vectors.unwrap_or(false);
        // One request-scoped wallclock for every entity in the response
        // (Issue #3391).
        let now = time::now();
        let edges: Vec<EdgeResponse> = edges
            .map(|e| self.edge_to_response(&e, include_vectors, now))
            .filter(|resp| prov_filter.is_none_or(|f| f.matches(resp.provenance.as_ref())))
            .collect();
        let count = edges.len();
        let mut response = json!({
            "count": count
        });
        Self::attach_completeness(&mut response, 0, 0, false, Some(count));
        self.success_page(response, "edges", &edges)
    }

    /// Fetch a node, optionally as of a bi-temporal coordinate.
    fn get_node_maybe_at(
        &self,
        node_id: NodeId,
        temporal: Option<(Timestamp, Timestamp)>,
    ) -> Result<crate::core::Node, crate::core::error::Error> {
        match temporal {
            Some((vt, tt)) => self.db.get_node_at_time(node_id, vt, tt),
            None => self.db.get_node(node_id),
        }
    }

    /// Fetch an edge, optionally as of a bi-temporal coordinate.
    fn get_edge_maybe_at(
        &self,
        edge_id: EdgeId,
        temporal: Option<(Timestamp, Timestamp)>,
    ) -> Result<crate::core::Edge, crate::core::error::Error> {
        match temporal {
            Some((vt, tt)) => self.db.get_edge_at_time(edge_id, vt, tt),
            None => self.db.get_edge(edge_id),
        }
    }

    /// Fetch one candidate edge exactly once, check its label (unless the id
    /// list is already known to be label-filtered), and resolve the "next"
    /// node for this hop via `next_of` -- e.g. `|e| e.target` for an edge
    /// reached through the outgoing side, `|e| e.source` for the incoming
    /// side. Folding the label check and the source/target extraction into
    /// a single fetch avoids reconstructing the same edge twice per hop on
    /// the temporal path (each `get_edge_at_time` call is an index lookup
    /// plus a property reconstruction), and resolving `next_of` per-edge
    /// (rather than from the caller's top-level `direction` string) is what
    /// keeps a `"both"`-direction traversal correct: an edge discovered via
    /// the incoming side must resolve to `edge.source`, never `edge.target`.
    fn resolve_edge_hop(
        &self,
        edge_id: EdgeId,
        edge_label: &str,
        already_label_filtered: bool,
        next_of: impl Fn(&crate::core::Edge) -> NodeId,
        temporal: Option<(Timestamp, Timestamp)>,
    ) -> Option<NodeId> {
        let edge = self.get_edge_maybe_at(edge_id, temporal).ok()?;
        if !already_label_filtered && !self.matches_label(edge.label, edge_label) {
            return None;
        }
        Some(next_of(&edge))
    }

    /// Enumerate the next-hop node ids for a traversal step, optionally as
    /// of a bi-temporal coordinate. Current-state outgoing lookups are
    /// pre-filtered by label at the storage layer; every other combination
    /// (incoming, or the temporal index -- which has no label-aware
    /// incoming variant and, for outgoing, an existing
    /// `TemporalAdjacencyIndex::get_outgoing_with_label_at_time` that isn't
    /// yet plumbed through `HistoricalStorage`/`AletheiaDB`'s public API) is
    /// filtered by fetching each candidate edge once via `resolve_edge_hop`.
    fn traversal_next_hops(
        &self,
        current_id: NodeId,
        edge_label: &str,
        direction: &str,
        temporal: Option<(Timestamp, Timestamp)>,
    ) -> Vec<NodeId> {
        let outgoing = || -> Vec<NodeId> {
            match temporal {
                Some((vt, tt)) => self
                    .db
                    .get_outgoing_edges_at_time(current_id, vt, tt)
                    .into_iter()
                    .filter_map(|eid| {
                        self.resolve_edge_hop(eid, edge_label, false, |e| e.target, temporal)
                    })
                    .collect(),
                None => self
                    .db
                    .get_outgoing_edges_with_label(current_id, edge_label)
                    .into_iter()
                    .filter_map(|eid| {
                        self.resolve_edge_hop(eid, edge_label, true, |e| e.target, temporal)
                    })
                    .collect(),
            }
        };
        let incoming = || -> Vec<NodeId> {
            match temporal {
                Some((vt, tt)) => self.db.get_incoming_edges_at_time(current_id, vt, tt),
                None => self.db.get_incoming_edges(current_id),
            }
            .into_iter()
            .filter_map(|eid| self.resolve_edge_hop(eid, edge_label, false, |e| e.source, temporal))
            .collect()
        };

        match direction {
            "incoming" => incoming(),
            "both" => {
                let mut hops = outgoing();
                hops.extend(incoming());
                hops
            }
            _ => outgoing(),
        }
    }

    fn handle_traverse(&self, args: serde_json::Value) -> CallToolResult {
        // Snapshot-anchored cursor paging (Issue #3360). Unlike the id-keyset
        // node/adjacency scans, a DFS result order is not a simple id keyset,
        // so traverse's cursor pins the bi-temporal snapshot (making every
        // continuation page consistent -- AC2) and continues by an internal
        // offset over the deterministic DFS order (v1; a depth-independent
        // keyset traversal is a documented follow-up). The offset path below
        // is unchanged for backward compatibility.
        if Self::cursor_requested(&args) {
            if Self::has_provenance_filter_args(&args) {
                return self.provenance_filter_cursor_unsupported().into();
            }
            if let Err(result) = self.reject_parallel("traverse", &args) {
                return result.into();
            }
            // Issue #3349: a narrowing namespace scope does not compose with the
            // #3360 cursor path in v1 — fail closed.
            if let Err(result) = self.reject_unsupported_scope(
                &args.get("namespace").cloned(),
                "namespace scope does not compose with cursor paging (use_cursor) in v1; use \
                 offset/limit paging with the scope instead, or \"all\".",
            ) {
                return result.into();
            }
            return self.run_traverse_cursor(&args).into_call_result();
        }

        // Issue #3348: parse the optional provenance filter before consuming args.
        let run = || {
            let filter = self.parse_provenance_filter(&args)?;
            self.run_traverse(self.parse_args(args)?, filter.as_ref())
        };
        run().into_call_result()
    }

    /// Offset-paged `traverse` on a typed request (the cursor path is
    /// dispatched by [`Self::handle_traverse`] before this runs).
    fn run_traverse(
        &self,
        req: TraverseRequest,
        prov_filter: Option<&crate::core::ProvenanceFilter>,
    ) -> ToolResult<CallToolResult> {
        let start_id = self.node_id_arg(req.start_node_id)?;
        let temporal =
            self.resolve_bitemporal_as_of(&req.as_of_valid_time, &req.as_of_transaction_time)?;

        // Apply resource limits to prevent DoS. A page must be able to carry a
        // continuation cursor, so the limit is at least 1 (limit:0 would
        // otherwise report has_more:true with next_offset==offset, a
        // non-progressing page that traps a paginating caller in a loop).
        let page = TraversePage {
            depth: req.depth.unwrap_or(1).min(MAX_TRAVERSAL_DEPTH),
            limit: req
                .limit
                .unwrap_or(DEFAULT_RESULT_LIMIT)
                .clamp(1, MAX_RESULT_LIMIT),
            offset: req.offset.unwrap_or(0).min(MAX_PAGINATION_OFFSET),
            temporal,
            now: time::now(),
        };
        let direction = req.direction.as_deref().unwrap_or("outgoing");

        // Issue #3349 (FIX2 / PR3d): resolve an omitted scope to the `default`
        // namespace only (isolated-by-default). An explicit *non-default*
        // narrowing scope routes through the boundary-enforcing scoped BFS (a hop
        // is crossed only if the edge's own namespace AND the far node's
        // namespace are in scope, so a scope cannot leak via transit through an
        // out-of-scope node) — now for all three directions (outgoing, incoming,
        // both; PR3d). The `default` scope — whether omitted or explicit — and
        // the `all` selector run the full unscoped DFS below, which preserves the
        // path/depth result shape and every traversal direction; the `default`
        // case then drops any non-default node from the returned page so an
        // omitted read stays default-isolated (a pre-namespace database is all
        // `default`, so nothing is dropped and the result is byte-identical).
        let scope = self.parse_opt_scope(&req.namespace)?.unwrap_or_default();
        let default_only = match &scope {
            crate::core::namespace::NamespaceScope::All => false,
            crate::core::namespace::NamespaceScope::Single(ns) if ns.is_default() => true,
            _ => {
                return self.run_traverse_scoped(
                    &req,
                    &scope,
                    start_id,
                    direction,
                    &page,
                    prov_filter,
                );
            }
        };

        let walk = TraversalWalk {
            start_id,
            edge_label: req.edge_label.clone(),
            direction: direction.to_string(),
            include_vectors: req.include_vectors.unwrap_or(false),
        };
        let (mut results, has_more) = self.run_traversal(&walk, &page);

        // Issue #3348: apply the provenance filter to this page's returned
        // nodes (each carries its per-version provenance, resolved at the
        // temporal coordinate when `as_of_*` is set -- AC3). `page_window` is
        // the pre-filter page size, so `next_offset` still advances over the
        // unfiltered DFS order (gap-free/dup-free); a page may hold fewer than
        // `limit` results. The filter constrains the returned nodes, not which
        // edges the DFS follows (edge-provenance-gated path pruning is a
        // documented follow-up).
        let page_window = results.len();
        // Default-scope isolation (#3349 FIX2): drop any non-default node from
        // the page (its response carries `Some(namespace)`; the default
        // namespace is elided to `None`). `page_window` above is the pre-filter
        // DFS page size, so `next_offset` still advances over the unfiltered DFS
        // order (gap-free/dup-free), exactly like the provenance filter.
        // Semantics note (#3349): this `default` path filters returned nodes, not
        // the crossed edges, so it preserves the path/depth DFS result shape for
        // every direction. An explicit narrowing scope instead routes through the
        // boundary-enforcing scoped BFS above (all directions, PR3d), which never
        // crosses an out-of-scope edge/node; the two paths differ in shape by
        // design (see `run_traverse_scoped`).
        let mut offsets = Vec::with_capacity(page_window);
        let mut at = page.offset as u64;
        results.retain(|r| {
            let keep = (!default_only || r.node.namespace.is_none())
                && prov_filter.is_none_or(|f| f.matches(r.node.provenance.as_ref()));
            if keep {
                offsets.push(at);
            }
            at += 1;
            keep
        });

        let mut response = Self::traverse_page_json(results.len(), temporal);
        // The matching total would require exhausting the traversal, so
        // `total_matching` is omitted; `has_more`/`next_offset` carry the
        // completeness signal.
        Self::attach_completeness(&mut response, page.offset, page_window, has_more, None);
        let mut result =
            self.success_offset_page(response, "results", &results, page.offset, offsets)?;
        ReadPoints::at(temporal).attach_to(&mut result);
        Ok(result)
    }

    /// The `{count, as_of_*?}` fields shared by the scoped and unscoped
    /// offset-paged `traverse` responses.
    fn traverse_page_json(
        count: usize,
        temporal: Option<(Timestamp, Timestamp)>,
    ) -> serde_json::Value {
        match temporal {
            Some((vt, tt)) => json!({
                "count": count,
                "as_of_valid_time": time::to_iso8601(vt),
                "as_of_transaction_time": time::to_iso8601(tt),
            }),
            None => json!({
                "count": count,
            }),
        }
    }

    /// Namespace-scoped `traverse` (Issue #3349). Routes through the
    /// boundary-enforcing scoped BFS (`traverse_scoped` / `traverse_scoped_as_of`)
    /// so an edge is crossed only when the edge's own namespace AND the target
    /// node's namespace are in scope — a scope can never leak across the
    /// boundary or via transit through an out-of-scope node.
    ///
    /// All three directions (`outgoing`, `incoming`, `both`) are supported and
    /// boundary-scoped (Issue #3349, PR3d): the boundary rule (edge.ns ∧
    /// far-node.ns ∈ scope) applies symmetrically. The scoped BFS returns the
    /// reachable in-scope node **set** (sorted by id), so each result carries its
    /// `node` while `depth`/`path` are omitted — the boundary-correct set, not
    /// per-path detail (unchanged from the shipped outgoing scoped path). It does
    /// not compose with the #3360 cursor / #3353 token-budget shaping (offset
    /// paging applies).
    fn run_traverse_scoped(
        &self,
        req: &TraverseRequest,
        scope: &crate::core::namespace::NamespaceScope,
        start_id: NodeId,
        direction: &str,
        page: &TraversePage,
        prov_filter: Option<&crate::core::ProvenanceFilter>,
    ) -> ToolResult<CallToolResult> {
        // Issue #3349 (PR3d): all three traversal directions are boundary-scoped.
        // The boundary rule (edge.ns ∧ far-node.ns ∈ scope) applies symmetrically
        // for outgoing (→ target), incoming (source →), and both.
        let traverse_direction = match direction {
            "outgoing" => crate::db::namespace_query::TraverseDirection::Outgoing,
            "incoming" => crate::db::namespace_query::TraverseDirection::Incoming,
            "both" => crate::db::namespace_query::TraverseDirection::Both,
            other => {
                return Err(self.invalid_argument(&format!(
                    "invalid traverse direction {other:?}; expected \"outgoing\", \
                         \"incoming\", or \"both\""
                )));
            }
        };
        // The scoped BFS takes an optional edge label; the MCP tool always
        // supplies one (a required field), so restrict to that relationship.
        let edge_label = Some(req.edge_label.as_str());
        let reachable = match page.temporal {
            Some((vt, tt)) => self.db.traverse_scoped_as_of_directed(
                start_id,
                edge_label,
                traverse_direction,
                page.depth,
                vt,
                tt,
                scope,
            ),
            None => self.db.traverse_scoped_directed(
                start_id,
                edge_label,
                traverse_direction,
                page.depth,
                scope,
            ),
        }
        .map_err(|e| self.db_error(e))?;

        let total = reachable.len();
        let include_vectors = req.include_vectors.unwrap_or(false);
        let mut results: Vec<ScopedTraversalResult> = Vec::new();
        let mut offsets = Vec::new();
        let window = reachable
            .into_iter()
            .enumerate()
            .skip(page.offset)
            .take(page.limit);
        for (at, node_id) in window {
            let node = match page.temporal {
                Some((vt, tt)) => self.db.get_node_at_time(node_id, vt, tt),
                None => self.db.get_node(node_id),
            };
            if let Ok(node) = node {
                let resp = self.node_to_response(&node, include_vectors, page.now);
                if prov_filter.is_none_or(|f| f.matches(resp.provenance.as_ref())) {
                    offsets.push(at as u64);
                    results.push(ScopedTraversalResult { node: resp });
                }
            }
        }

        let has_more = page.offset.saturating_add(page.limit) < total;
        let mut response = Self::traverse_page_json(results.len(), page.temporal);
        Self::attach_completeness(
            &mut response,
            page.offset,
            page.limit,
            has_more,
            Some(total),
        );
        let mut result =
            self.success_offset_page(response, "results", &results, page.offset, offsets)?;
        ReadPoints::at(page.temporal).attach_to(&mut result);
        Ok(result)
    }

    /// The DFS core of `traverse`, shared by the offset path and the
    /// snapshot-anchored cursor path (Issue #3360). Returns the page of
    /// results (after skipping `offset`, taking `limit`) and whether more
    /// remain. Behavior is identical to the pre-refactor inline loop.
    fn run_traversal(
        &self,
        walk: &TraversalWalk,
        window: &TraversePage,
    ) -> (Vec<TraversalResult>, bool) {
        let TraversalWalk {
            start_id,
            ref edge_label,
            ref direction,
            include_vectors,
        } = *walk;
        let TraversePage {
            depth,
            limit,
            offset,
            temporal,
            now,
        } = *window;
        // Use depth-first search (DFS) traversal.
        // DFS is chosen for memory efficiency: it processes nodes immediately rather than
        // queuing all nodes at each level. For large graphs with high branching factors,
        // this significantly reduces peak memory usage compared to BFS.
        let mut results: Vec<TraversalResult> = Vec::new();
        // The smallest depth at which each node was reached. A node that comes
        // up again at a smaller depth is followed again: the first, longer path
        // had fewer hops left (Issue #4247).
        let mut visited: std::collections::HashMap<u64, usize> = std::collections::HashMap::new();
        let mut frontier: Vec<(NodeId, Vec<u64>, usize)> =
            vec![(start_id, vec![start_id.as_u64()], 0)];
        // Caches whether a node exists as of `temporal`, so a node already
        // resolved (via the results-push lookup below, or a prior visit) is
        // never re-fetched just to decide whether to keep expanding past it.
        // Only consulted on the temporal path: the current-state path never
        // gated edge-following on node existence (an edge left dangling by a
        // non-cascade delete_node is documented, pre-existing behavior --
        // see CLAUDE.md's "Orphaned Edges" section -- and stays unchanged).
        let mut node_exists_cache: std::collections::HashMap<u64, bool> =
            std::collections::HashMap::new();
        // Offset pagination + completeness: `produced` counts every resolved
        // result node in traversal order; the first `offset` are skipped (a
        // prior page), the next `limit` are collected. Once the page is full
        // we expand the last collected node's own out-edges as usual (so
        // graph structure discovery for this hop isn't cut short), then stop:
        // `has_more` is read off whatever remains on `frontier` rather than by
        // resolving one further node. That peek-by-resolution would otherwise
        // force expansion through dangling/orphaned edges (current-state mode
        // keeps expanding past unresolvable nodes -- see the Err(_) arm below)
        // in search of a single confirmable result, which can walk the entire
        // remaining reachable subgraph just to answer `has_more`. Reading the
        // frontier instead is O(1) and conservative: it may say `true` when
        // the remaining candidates are all dangling and the next page would
        // in fact be empty, but it never requires unbounded work and never
        // under-reports.
        let mut produced: usize = 0;
        let mut has_more = false;

        while let Some((current_id, path, current_depth)) = frontier.pop() {
            let mut current_exists = true;
            let reached = visited.get(&current_id.as_u64()).copied();
            if current_depth > 0 && reached.is_none_or(|depth| current_depth < depth) {
                visited.insert(current_id.as_u64(), current_depth);
            }
            if current_depth > 0 && reached.is_none() {
                match self.get_node_maybe_at(current_id, temporal) {
                    Ok(node) => {
                        produced += 1;
                        if produced > offset && results.len() < limit {
                            results.push(TraversalResult {
                                node: self.node_to_response(&node, include_vectors, now),
                                path: path.clone(),
                                depth: current_depth,
                            });
                        }
                    }
                    // Non-temporal: preserve the historical "keep expanding
                    // regardless" behavior. Temporal: a node absent at the
                    // coordinate must not have its edges followed further --
                    // otherwise nodes only reachable through it would
                    // surface despite being excluded from `results`.
                    Err(_) => current_exists = temporal.is_none(),
                }
                if temporal.is_some() {
                    node_exists_cache.insert(current_id.as_u64(), current_exists);
                }
            } else if temporal.is_some() {
                current_exists = *node_exists_cache
                    .entry(current_id.as_u64())
                    .or_insert_with(|| self.get_node_maybe_at(current_id, temporal).is_ok());
            }

            if current_depth < depth && current_exists {
                let next_ids =
                    self.traversal_next_hops(current_id, edge_label, direction, temporal);

                for next_id in next_ids {
                    let reached = visited.get(&next_id.as_u64());
                    if reached.is_none_or(|&depth| current_depth + 1 < depth) {
                        let mut new_path = path.clone();
                        new_path.push(next_id.as_u64());
                        frontier.push((next_id, new_path, current_depth + 1));
                    }
                }
            }

            if results.len() >= limit {
                has_more = !frontier.is_empty();
                break;
            }
        }

        (results, has_more)
    }

    /// Cursor-mode `traverse` (Issue #3360): snapshot-pinned offset
    /// continuation. On the first page the bi-temporal snapshot is pinned
    /// (to the request's `as_of_*` coordinate, its transaction time no later
    /// than now, or to "now" if none was given, so a current-state traversal still becomes a consistent point-in-time
    /// scan for the duration of the cursor). Every continuation re-walks the
    /// deterministic DFS as of that pinned snapshot and skips the already-seen
    /// prefix, so all pages reflect one consistent moment.
    fn run_traverse_cursor(&self, args: &serde_json::Value) -> ToolResult<CallToolResult> {
        let now = time::now();

        // Resolve page parameters, start node, and pinned snapshot, from the
        // token when resuming or from the request on the first page.
        let (walk, mut page) = match args.get("cursor").and_then(|v| v.as_str()) {
            Some(token) => self.resume_traverse_cursor(token, now)?,
            None => self.first_traverse_cursor(args, now)?,
        };

        let (results, has_more) = self.run_traversal(&walk, &page.window);
        let count = results.len();

        let mut obj = serde_json::Map::new();
        obj.insert("count".to_string(), json!(count));
        Self::insert_cursor_snapshot(&mut obj, page.cursor.snapshot);
        obj.insert("has_more".to_string(), json!(has_more));
        obj.insert("paging".to_string(), json!("cursor"));

        let filters = json!({
            "start_node_id": walk.start_id.as_u64(),
            "edge_label": walk.edge_label,
            "direction": walk.direction,
            "depth": page.window.depth,
            "include_vectors": walk.include_vectors,
        });
        if has_more {
            // The continuation offset advances by the number of rows emitted.
            // A token budget that cuts the page replaces the cursor (see
            // `resume.rs`).
            let off = (page.window.offset + count) as u64;
            page.cursor.parent_cid =
                self.attach_cursor(&mut obj, &page.cursor, &filters, |payload| {
                    payload.off = off;
                })?;
        } else {
            self.cursors.finish(&page.cursor.parent_cid);
        }

        let mut start = Self::cursor_payload(&page.cursor, filters);
        start.off = page.window.offset as u64;
        let positions = PagePositions::Cursor {
            start: Box::new(start),
            rows: CursorRows::Offset,
        };
        self.positioned_page(obj, "results", &results, &positions)
    }

    /// Rebuild a cursor-mode `traverse` page from its continuation token.
    fn resume_traverse_cursor(
        &self,
        token: &str,
        now: Timestamp,
    ) -> ToolResult<(TraversalWalk, TraverseCursorPage)> {
        let (cursor, payload) = self.resume_cursor("traverse", token)?;
        let f = &payload.filters;
        let walk = TraversalWalk {
            start_id: self.node_id_arg(f["start_node_id"].as_u64().unwrap_or(0))?,
            edge_label: f["edge_label"].as_str().unwrap_or("").to_string(),
            direction: f["direction"].as_str().unwrap_or("outgoing").to_string(),
            include_vectors: cursor.include_vectors,
        };
        let window = TraversePage {
            depth: f["depth"].as_u64().unwrap_or(1) as usize,
            limit: cursor.limit,
            offset: payload.off as usize,
            temporal: Some(cursor.snapshot),
            now,
        };
        Ok((walk, TraverseCursorPage { cursor, window }))
    }

    /// Parse the first page of a cursor-mode `traverse` and pin its snapshot.
    /// If no as_of was supplied, anchor at "now" so the whole scan is
    /// consistent.
    fn first_traverse_cursor(
        &self,
        args: &serde_json::Value,
        now: Timestamp,
    ) -> ToolResult<(TraversalWalk, TraverseCursorPage)> {
        let start_id = self.node_id_arg(
            args.get("start_node_id")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
        )?;
        let as_of = self.resolve_bitemporal_as_of(
            &Self::arg_str(args, "as_of_valid_time"),
            &Self::arg_str(args, "as_of_transaction_time"),
        )?;
        let snapshot = self.cursor_snapshot(as_of)?;
        let cursor = CursorPage::first("traverse", args, snapshot);
        let walk = TraversalWalk {
            start_id,
            edge_label: Self::arg_str(args, "edge_label").unwrap_or_default(),
            direction: Self::arg_str(args, "direction").unwrap_or_else(|| "outgoing".into()),
            include_vectors: cursor.include_vectors,
        };
        let window = TraversePage {
            depth: args
                .get("depth")
                .and_then(|v| v.as_u64())
                .map(|d| d as usize)
                .unwrap_or(1)
                .min(MAX_TRAVERSAL_DEPTH),
            limit: cursor.limit,
            offset: 0,
            temporal: Some(snapshot),
            now,
        };
        Ok((walk, TraverseCursorPage { cursor, window }))
    }

    // ========================================================================
    // Semantic-search analysis tools (Issue #2907)
    //
    // Advertised unconditionally (Design A). The real handler bodies live under
    // `#[cfg(feature = "semantic-search")]`; a `#[cfg(not(...))]` twin returns
    // the structured `semantic_search_unavailable` FAILED_PRECONDITION so a
    // caller on a build without the feature gets an actionable error rather than
    // an "unknown tool".
    // ========================================================================

    /// Structured `FAILED_PRECONDITION` returned by every semantic-search tool
    /// when the `semantic-search` feature is not compiled into this build
    /// (Issue #2907). Mirrors the cypher `language_unavailable` pattern.
    #[cfg(not(feature = "semantic-search"))]
    fn semantic_search_unavailable(&self, tool: &str) -> CallToolResult {
        self.error_result(
            McpError::new(
                McpErrorCode::FailedPrecondition,
                format!(
                    "Tool '{tool}' requires the `semantic-search` feature, which is not compiled \
                     into this build. Rebuild AletheiaDB with `--features semantic-search` to \
                     enable it."
                ),
            )
            .details(json!({
                "tool": tool,
                "required_feature": "semantic-search",
            })),
        )
        .into()
    }

    #[cfg(not(feature = "semantic-search"))]
    fn handle_semantic_path(&self, _args: serde_json::Value) -> CallToolResult {
        self.semantic_search_unavailable("semantic_path")
    }

    #[cfg(feature = "semantic-search")]
    fn handle_semantic_path(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_semantic_path(req))
            .into_call_result()
    }

    #[cfg(feature = "semantic-search")]
    fn run_semantic_path(&self, req: SemanticPathRequest) -> ToolResult<CallToolResult> {
        let start = self.node_id_arg(req.start)?;
        let end = self.node_id_arg(req.end)?;
        self.require_vector_index(&req.property_name)?;
        // Clamp depth and derive a bounded expansion budget (DoS protection —
        // the plain A* search is unbounded).
        let max_depth = req
            .max_depth
            .unwrap_or(MAX_TRAVERSAL_DEPTH)
            .clamp(1, MAX_TRAVERSAL_DEPTH);
        let max_expansions = max_depth.saturating_mul(SEMANTIC_PATH_EXPANSIONS_PER_DEPTH);

        let navigator =
            crate::semantic_search::semantic_navigator::SemanticNavigator::new(&self.db);
        use crate::semantic_search::semantic_navigator::PathSearchOutcome;
        match navigator.find_path_bounded(start, end, &req.property_name, max_expansions) {
            Ok(PathSearchOutcome::Found(path)) => {
                let ids: Vec<u64> = path.iter().map(|n| n.as_u64()).collect();
                Ok(self.success_json(json!({
                    "path": ids,
                    "length": path.len(),
                    "start": req.start,
                    "end": req.end,
                    "property_name": req.property_name,
                })))
            }
            // A genuinely disconnected pair is a NORMAL outcome, not a server
            // bug: report NOT_FOUND (non-retriable) rather than INTERNAL, so an
            // LLM treats it as "no such route" instead of escalating.
            Ok(PathSearchOutcome::NoPath) => Err(self.error_result(McpError::new(
                McpErrorCode::NotFound,
                format!(
                    "no path found between nodes {} and {} within max_depth {}",
                    req.start, req.end, max_depth
                ),
            ))),
            // The DoS-protection expansion budget was exhausted before a path
            // was found. This is a resource-limit refusal (FAILED_PRECONDITION,
            // matching StorageError::CapacityExceeded's classification), not an
            // internal error: the caller can lower max_depth or pick closer
            // endpoints and retry a smaller search.
            Ok(PathSearchOutcome::BudgetExhausted { max_expansions }) => Err(self.error_result(
                McpError::new(
                    McpErrorCode::FailedPrecondition,
                    format!(
                        "semantic path search hit its expansion budget of {max_expansions} \
                             node expansions before finding a path; lower max_depth or choose \
                             closer endpoints"
                    ),
                )
                .details(json!({
                    "reason": "expansion_budget_exceeded",
                    "max_expansions": max_expansions,
                })),
            )),
            Err(e) => Err(self.db_error(e)),
        }
    }

    #[cfg(not(feature = "semantic-search"))]
    fn handle_concept_analogy(&self, _args: serde_json::Value) -> CallToolResult {
        self.semantic_search_unavailable("concept_analogy")
    }

    #[cfg(feature = "semantic-search")]
    fn handle_concept_analogy(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_concept_analogy(req))
            .into_call_result()
    }

    #[cfg(feature = "semantic-search")]
    fn run_concept_analogy(&self, req: ConceptAnalogyRequest) -> ToolResult<CallToolResult> {
        let a = self.node_id_arg(req.a)?;
        let b = self.node_id_arg(req.b)?;
        let c = self.node_id_arg(req.c)?;
        self.require_vector_index(&req.property_name)?;
        let k = req.k.unwrap_or(DEFAULT_VECTOR_K).clamp(1, MAX_VECTOR_K);
        let algebra = crate::semantic_search::concept_algebra::ConceptAlgebra::new(&self.db)
            .with_property(&req.property_name);
        match algebra.analogy(a, b, c, k) {
            Ok(results) => Ok(self.success_json(Self::rank_response(&results, &req.property_name))),
            Err(e) => Err(self.db_error(e)),
        }
    }

    #[cfg(not(feature = "semantic-search"))]
    fn handle_concept_mean(&self, _args: serde_json::Value) -> CallToolResult {
        self.semantic_search_unavailable("concept_mean")
    }

    #[cfg(feature = "semantic-search")]
    fn handle_concept_mean(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_concept_mean(req))
            .into_call_result()
    }

    #[cfg(feature = "semantic-search")]
    fn run_concept_mean(&self, req: ConceptMeanRequest) -> ToolResult<CallToolResult> {
        if req.nodes.len() > MAX_RESULT_LIMIT {
            return Err(self.invalid_argument(&format!(
                "Too many nodes ({}); at most {} are accepted.",
                req.nodes.len(),
                MAX_RESULT_LIMIT
            )));
        }
        let nodes = req
            .nodes
            .iter()
            .map(|&raw| self.node_id_arg(raw))
            .collect::<ToolResult<Vec<_>>>()?;
        self.require_vector_index(&req.property_name)?;
        let k = req.k.unwrap_or(DEFAULT_VECTOR_K).clamp(1, MAX_VECTOR_K);
        let algebra = crate::semantic_search::concept_algebra::ConceptAlgebra::new(&self.db)
            .with_property(&req.property_name);
        match algebra.mean(&nodes, k) {
            Ok(results) => Ok(self.success_json(Self::rank_response(&results, &req.property_name))),
            Err(e) => Err(self.db_error(e)),
        }
    }

    #[cfg(not(feature = "semantic-search"))]
    fn handle_find_duplicate_candidates(&self, _args: serde_json::Value) -> CallToolResult {
        self.semantic_search_unavailable("find_duplicate_candidates")
    }

    #[cfg(feature = "semantic-search")]
    fn handle_find_duplicate_candidates(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_find_duplicate_candidates(req))
            .into_call_result()
    }

    #[cfg(feature = "semantic-search")]
    fn run_find_duplicate_candidates(
        &self,
        req: FindDuplicateCandidatesRequest,
    ) -> ToolResult<CallToolResult> {
        let node_id = self.node_id_arg(req.node_id)?;
        self.require_vector_index(&req.property_name)?;
        let threshold = req.threshold.unwrap_or(0.9);
        if !(0.0..=1.0).contains(&threshold) {
            return Err(
                self.invalid_argument(&format!("threshold must be in [0, 1] (got {threshold})."))
            );
        }
        let limit = req.limit.unwrap_or(DEFAULT_VECTOR_K).clamp(1, MAX_VECTOR_K);
        let detector = crate::semantic_search::highlander::HighlanderDetector::new(&self.db);
        match detector.find_duplicates_in(&req.property_name, node_id, threshold, limit) {
            Ok(results) => {
                // The underlying similarity query resolves against the target's
                // own embedding, so it can return the target itself (similarity
                // ~= 1.0). A node is never its own duplicate — filter it out.
                let candidates: Vec<serde_json::Value> = results
                    .iter()
                    .filter(|(id, _)| *id != node_id)
                    .map(|(id, sim)| json!({ "node_id": id.as_u64(), "similarity": sim }))
                    .collect();
                let count = candidates.len();
                Ok(self.success_json(json!({
                    "candidates": candidates,
                    "count": count,
                    "threshold": threshold,
                    "target": req.node_id,
                })))
            }
            Err(e) => Err(self.db_error(e)),
        }
    }

    #[cfg(not(feature = "semantic-search"))]
    fn handle_semantic_horizon(&self, _args: serde_json::Value) -> CallToolResult {
        self.semantic_search_unavailable("semantic_horizon")
    }

    #[cfg(feature = "semantic-search")]
    fn handle_semantic_horizon(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_semantic_horizon(req))
            .into_call_result()
    }

    #[cfg(feature = "semantic-search")]
    fn run_semantic_horizon(&self, req: SemanticHorizonRequest) -> ToolResult<CallToolResult> {
        let seed = self.node_id_arg(req.seed)?;
        if !(0.0..=1.0).contains(&req.threshold) {
            return Err(self.invalid_argument(&format!(
                "threshold must be in [0, 1] (got {}).",
                req.threshold
            )));
        }
        self.require_vector_index(&req.property_name)?;
        let max_depth = req
            .max_depth
            .unwrap_or(MAX_TRAVERSAL_DEPTH)
            .clamp(1, MAX_TRAVERSAL_DEPTH);
        let engine = crate::semantic_search::horizon::HorizonEngine::new(&self.db);
        match engine.map_horizon(seed, &req.property_name, req.threshold, max_depth) {
            Ok(result) => {
                let mut interior: Vec<u64> = result.interior.iter().map(|n| n.as_u64()).collect();
                interior.sort_unstable();
                let mut horizon: Vec<u64> = result.horizon.iter().map(|n| n.as_u64()).collect();
                horizon.sort_unstable();
                Ok(self.success_json(json!({
                    "seed": req.seed,
                    "threshold": req.threshold,
                    "max_depth": max_depth,
                    "interior_count": interior.len(),
                    "horizon_count": horizon.len(),
                    "interior": interior,
                    "horizon": horizon,
                })))
            }
            // The visited-node DoS cap (a resource-limit refusal) surfaces as a
            // FAILED_PRECONDITION naming the cap, not an INTERNAL error, so a
            // caller knows to narrow the query (lower max_depth / raise
            // threshold) rather than escalate a server bug.
            Err(crate::core::error::Error::Storage(
                crate::core::error::StorageError::CapacityExceeded { limit, .. },
            )) => Err(self.error_result(
                McpError::new(
                    McpErrorCode::FailedPrecondition,
                    format!(
                        "semantic horizon search hit its visited-node cap of {limit} nodes; \
                         narrow the query by lowering max_depth or raising threshold"
                    ),
                )
                .details(json!({
                    "reason": "visit_cap_exceeded",
                    "max_visited_nodes": limit,
                })),
            )),
            Err(e) => Err(self.db_error(e)),
        }
    }

    #[cfg(not(feature = "semantic-search"))]
    fn handle_context_aspects(&self, _args: serde_json::Value) -> CallToolResult {
        self.semantic_search_unavailable("context_aspects")
    }

    #[cfg(feature = "semantic-search")]
    fn handle_context_aspects(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_context_aspects(req))
            .into_call_result()
    }

    #[cfg(feature = "semantic-search")]
    fn run_context_aspects(&self, req: ContextAspectsRequest) -> ToolResult<CallToolResult> {
        let node_id = self.node_id_arg(req.node_id)?;
        self.require_vector_index(&req.property_name)?;
        let k = req.k.unwrap_or(DEFAULT_VECTOR_K).clamp(1, MAX_VECTOR_K);
        let include_vectors = req.include_vectors.unwrap_or(false);
        let chameleon = crate::semantic_search::chameleon::Chameleon::new(&self.db);
        match chameleon.analyze_context(node_id, &req.property_name, k) {
            Ok(aspects) => {
                let aspects_json: Vec<serde_json::Value> = aspects
                    .iter()
                    .map(|aspect| {
                        // Sort exemplars by ascending node id for deterministic,
                        // reproducible LLM-facing output (Chameleon clustering
                        // order is not guaranteed stable). Mirrors the sorted
                        // interior/horizon sets in semantic_horizon.
                        let mut exemplars: Vec<u64> =
                            aspect.exemplars.iter().map(|n| n.as_u64()).collect();
                        exemplars.sort_unstable();
                        // Elide the centroid vector by default (#3220).
                        let centroid = if include_vectors {
                            json!(aspect.centroid)
                        } else {
                            json!({
                                "type": "vector",
                                "dim": aspect.centroid.len(),
                                "elided": true,
                            })
                        };
                        json!({
                            "weight": aspect.weight,
                            "exemplars": exemplars,
                            "centroid": centroid,
                        })
                    })
                    .collect();
                Ok(self.success_json(json!({
                    "node_id": req.node_id,
                    "count": aspects_json.len(),
                    "aspects": aspects_json,
                })))
            }
            Err(e) => Err(self.db_error(e)),
        }
    }

    /// Refuse with `FAILED_PRECONDITION` unless a vector index covers
    /// `property_name`.
    #[cfg(feature = "semantic-search")]
    fn require_vector_index(&self, property_name: &str) -> ToolResult<()> {
        if self.db.is_vector_index_enabled_for(property_name) {
            Ok(())
        } else {
            Err(self.failed_precondition(&format!(
                "Vector index not enabled for property '{property_name}'. Use \
                     enable_vector_index first."
            )))
        }
    }

    /// Shared response shape for the ranked concept-algebra tools
    /// (`concept_analogy`, `concept_mean`): `{results:[{node_id, score}], count,
    /// property_name}`.
    #[cfg(feature = "semantic-search")]
    fn rank_response(results: &[(NodeId, f32)], property_name: &str) -> serde_json::Value {
        let entries: Vec<serde_json::Value> = results
            .iter()
            .map(|(id, score)| json!({ "node_id": id.as_u64(), "score": score }))
            .collect();
        json!({
            "results": entries,
            "count": results.len(),
            "property_name": property_name,
        })
    }

    fn handle_find_similar(&self, args: serde_json::Value) -> CallToolResult {
        // Issue #3348: parse the optional provenance filter before consuming args.
        let prov_filter = match self.parse_provenance_filter(&args) {
            Ok(f) => f,
            Err(e) => return e.into(),
        };

        // Issue #3372: a `fusion_policy` re-ranks by the fused score; without
        // one the similarity-only path runs. Feature-gated: the param is only
        // advertised/parsed when `semantic-retrieval-fusion` is compiled.
        #[cfg(feature = "semantic-retrieval-fusion")]
        let policy = match self.parse_fusion_policy(&args) {
            Ok(p) => p,
            Err(e) => return e.into(),
        };

        let req: FindSimilarRequest = match self.parse_args(args) {
            Ok(r) => r,
            Err(e) => return e.into(),
        };

        #[cfg(feature = "semantic-retrieval-fusion")]
        if let Some(policy) = policy {
            return self
                .run_find_similar_fused(&req, &policy, prov_filter.as_ref())
                .into_call_result();
        }

        self.run_find_similar(req, prov_filter.as_ref())
            .into_call_result()
    }

    /// The `(k, offset)` page window of a `find_similar` request, after the
    /// index and embedding-dimension checks every path shares.
    ///
    /// A page must be able to carry a continuation cursor, so k is at least 1
    /// (k:0 would otherwise report has_more:true with next_offset==offset, a
    /// non-progressing page). The window (offset+k) is bounded by MAX_VECTOR_K
    /// so the over-fetch never asks the vector index for more than
    /// MAX_VECTOR_K+1 candidates regardless of offset. Vector-similarity
    /// pagination is therefore bounded to the top MAX_VECTOR_K matches; an
    /// offset beyond that horizon returns an empty, complete
    /// (`has_more: false`) page.
    fn find_similar_window(&self, req: &FindSimilarRequest) -> ToolResult<(usize, usize)> {
        let k = req.k.unwrap_or(DEFAULT_VECTOR_K).clamp(1, MAX_VECTOR_K);
        let offset = req
            .offset
            .unwrap_or(0)
            .min(MAX_PAGINATION_OFFSET)
            .min(MAX_VECTOR_K.saturating_sub(k));

        if !self.db.is_vector_index_enabled_for(&req.property_name) {
            return Err(self.failed_precondition(&format!(
                "Vector index not enabled for property '{}'. Use enable_vector_index first.",
                req.property_name
            )));
        }
        self.validate_embedding_dimensions(&req.embedding, &req.property_name)
            .map_err(|e| self.invalid_argument(&e))?;
        Ok((k, offset))
    }

    /// One ranked candidate as a response row, or `None` when the node is gone
    /// (a stale vector-index entry).
    fn similarity_result(
        &self,
        node_id: NodeId,
        score: f32,
        include_vectors: bool,
        now: Timestamp,
    ) -> Option<SimilarityResult> {
        self.db.get_node(node_id).ok().map(|node| SimilarityResult {
            node: self.node_to_response(&node, include_vectors, now),
            score,
            score_breakdown: None,
        })
    }

    /// The `{results, count}` page of `rows` at `offset`, with the completeness
    /// fields. `has_more` is whether a row lies past the page.
    fn similarity_page(
        &self,
        rows: Vec<SimilarityResult>,
        offset: usize,
        k: usize,
    ) -> ToolResult<CallToolResult> {
        let has_more = rows.len() > offset.saturating_add(k);
        let page: Vec<SimilarityResult> = rows.into_iter().skip(offset).take(k).collect();
        let count = page.len();
        let mut response = json!({
            "count": count,
        });
        Self::attach_completeness(&mut response, offset, k, has_more, None);
        self.success_page(response, "results", &page)
    }

    fn run_find_similar(
        &self,
        req: FindSimilarRequest,
        prov_filter: Option<&ProvenanceFilter>,
    ) -> ToolResult<CallToolResult> {
        let (k, offset) = self.find_similar_window(&req)?;

        // Issue #3349 (FIX2): an omitted scope resolves to the `default`
        // namespace only (isolated-by-default) and routes through the
        // filter-complete scoped k-NN (over-fetches until it has k genuinely
        // in-scope results — never k-then-drop), exactly like an explicit
        // narrowing scope. For a pre-namespace database (all data is `default`)
        // this returns the same top-k. Only the `all` selector falls through to
        // the full unscoped search below.
        let scope = self.parse_opt_scope(&req.namespace)?.unwrap_or_default();
        if !matches!(scope, crate::core::namespace::NamespaceScope::All) {
            return self.run_find_similar_scoped(&req, &scope, k, offset, prov_filter);
        }

        // Over-fetch one past the requested page (offset + k + 1, capped at
        // MAX_VECTOR_K + 1 by the offset bound) so we can tell whether more
        // similar nodes exist beyond this page (`has_more`) without a second
        // query. The matching total would need a full index scan, so
        // `total_matching` is omitted.
        //
        // Issue #3348 (AC6): when a provenance filter is active, over-fetch the
        // full candidate horizon (MAX_VECTOR_K + 1) and apply the filter to
        // CANDIDATES so the returned top-k are all filter-passing -- never a
        // post-truncation that returns fewer than k when >= k passing
        // candidates exist within the horizon. The horizon (MAX_VECTOR_K) is
        // the same resource bound the unfiltered path already enforces.
        let fetch_k = if prov_filter.is_some() {
            MAX_VECTOR_K.saturating_add(1)
        } else {
            k.saturating_add(offset).saturating_add(1)
        };
        let results = self
            .db
            .similarity_search(
                crate::SimilarityQuery::from_embedding(req.embedding)
                    .property(req.property_name)
                    .k(fetch_k),
            )
            .map_err(|e| self.db_error(e))?;
        let include_vectors = req.include_vectors.unwrap_or(false);
        // One request-scoped wallclock for every entity in the response
        // (Issue #3391).
        let now = time::now();

        if let Some(filter) = prov_filter {
            // Build each candidate (in descending score order), keep only
            // filter-passing ones, THEN page. Ranking order is preserved; only
            // per-candidate inclusion changes (AC6).
            let passing: Vec<SimilarityResult> = results
                .into_iter()
                .filter_map(|(node_id, score)| {
                    self.similarity_result(node_id, score, include_vectors, now)
                })
                .filter(|r| filter.matches(r.node.provenance.as_ref()))
                .collect();
            return self.similarity_page(passing, offset, k);
        }

        // `next_offset` advances by the requested window `k`, not the
        // (possibly smaller) resolved `count`: a since-deleted node behind a
        // stale vector-index entry is still one of the `k` candidates this
        // page consumed, so basing next_offset on `count` would re-skip into
        // already-consumed candidates and duplicate a row on the next page.
        let has_more = results.len() > offset.saturating_add(k);
        let page: Vec<SimilarityResult> = results
            .into_iter()
            .skip(offset)
            .take(k)
            .filter_map(|(node_id, score)| {
                self.similarity_result(node_id, score, include_vectors, now)
            })
            .collect();
        let count = page.len();
        let mut response = json!({
            "count": count
        });
        Self::attach_completeness(&mut response, offset, k, has_more, None);
        self.success_page(response, "results", &page)
    }

    /// Namespace-scoped `find_similar` (Issue #3349). Routes through the
    /// filter-complete scoped k-NN (`find_similar_by_embedding_in_scoped`), which
    /// over-fetches until it has the requested number of genuinely in-scope
    /// results (never k-then-drop); scores and ranking order match the unscoped
    /// search. Offset paging applies; it does not compose with the #3360 cursor
    /// or #3353 token-budget shaping in v1.
    fn run_find_similar_scoped(
        &self,
        req: &FindSimilarRequest,
        scope: &crate::core::namespace::NamespaceScope,
        k: usize,
        offset: usize,
        prov_filter: Option<&ProvenanceFilter>,
    ) -> ToolResult<CallToolResult> {
        // Over-fetch one past the page window so `has_more` is exact, capped at
        // the MAX_VECTOR_K resource horizon. When a provenance filter is active
        // fetch the full horizon so the returned top-k are all filter-passing.
        let fetch_k = if prov_filter.is_some() {
            MAX_VECTOR_K.saturating_add(1)
        } else {
            offset
                .saturating_add(k)
                .saturating_add(1)
                .min(MAX_VECTOR_K.saturating_add(1))
        };
        let ranked = self
            .db
            .find_similar_by_embedding_in_scoped(&req.property_name, &req.embedding, fetch_k, scope)
            .map_err(|e| self.db_error(e))?;

        let include_vectors = req.include_vectors.unwrap_or(false);
        let now = time::now();
        let built: Vec<SimilarityResult> = ranked
            .into_iter()
            .filter_map(|(node_id, score)| {
                self.similarity_result(node_id, score, include_vectors, now)
            })
            .filter(|r| prov_filter.is_none_or(|f| f.matches(r.node.provenance.as_ref())))
            .collect();
        self.similarity_page(built, offset, k)
    }

    /// Provenance-weighted fused `find_similar` (Issue #3372). Re-ranks the
    /// candidate set (scoped or unscoped, per #3349) by the fused score of
    /// similarity × provenance-confidence × temporal-recency, attaching a
    /// `score_breakdown` to each result. Composes with the #3348 provenance
    /// filter (applied per-candidate before paging) and #3349 namespace scoping.
    ///
    /// v1: `find_similar` has no temporal params, so recency is evaluated
    /// against the current wallclock (AS-OF fusion is satisfied on
    /// `hybrid_query`). The queried index must use the Cosine metric.
    #[cfg(feature = "semantic-retrieval-fusion")]
    fn run_find_similar_fused(
        &self,
        req: &FindSimilarRequest,
        policy: &crate::db::fusion::FusionPolicy,
        prov_filter: Option<&ProvenanceFilter>,
    ) -> ToolResult<CallToolResult> {
        use crate::db::fusion::fused_horizon;

        let (k, offset) = self.find_similar_window(req)?;
        // Fusion's similarity term assumes an already-`[0,1]` score, true only
        // for Cosine; reject other metrics rather than distorting the term
        // (mirrors `FusionError::UnsupportedMetric`).
        if let Some(err) = self.fusion_metric_precondition(&req.property_name) {
            return Err(err);
        }

        let scope = self.parse_opt_scope(&req.namespace)?.unwrap_or_default();

        // Over-fetch a `k`-scaled horizon (never a fixed page window) so a
        // geometrically-far but high-trust candidate can still win (AC4).
        let horizon = fused_horizon(k);
        let candidates: Vec<(NodeId, f32)> =
            if matches!(scope, crate::core::namespace::NamespaceScope::All) {
                self.db.similarity_search(
                    crate::SimilarityQuery::from_embedding(req.embedding.clone())
                        .property(req.property_name.as_str())
                        .k(horizon),
                )
            } else {
                self.db.find_similar_by_embedding_in_scoped(
                    &req.property_name,
                    &req.embedding,
                    horizon,
                    &scope,
                )
            }
            .map_err(|e| self.db_error(e))?;

        let include_vectors = req.include_vectors.unwrap_or(false);
        let now = time::now();
        let reference_now = now.wallclock();

        // Fuse each candidate, keeping the fused score alongside the result so we
        // can sort by it. Provenance-filter per-candidate (before paging).
        let mut scored: Vec<(f64, NodeId, SimilarityResult)> = Vec::with_capacity(candidates.len());
        for (node_id, similarity) in candidates {
            let Ok(node) = self.db.get_node(node_id) else {
                continue;
            };
            let response = self.node_to_response(&node, include_vectors, now);
            if !prov_filter.is_none_or(|f| f.matches(response.provenance.as_ref())) {
                continue;
            }
            let (confidence, valid_from_micros, recency_defaulted) =
                self.node_fusion_inputs(node.current_version);
            let recency = if recency_defaulted {
                crate::db::fusion::DEFAULT_NEUTRAL_RECENCY
            } else {
                policy.recency(reference_now, valid_from_micros)
            };
            let mut breakdown = policy.fuse(f64::from(similarity), confidence, recency);
            breakdown.recency_defaulted = recency_defaulted;
            let result = SimilarityResult {
                node: response,
                score: similarity,
                score_breakdown: Some(Self::fusion_breakdown_to_json(&breakdown)),
            };
            scored.push((breakdown.fused, node_id, result));
        }

        // Total-order sort by fused score (descending), stable node-id tie-break.
        scored.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.cmp(&b.1))
        });
        let rows = scored.into_iter().map(|(_, _, r)| r).collect();
        self.similarity_page(rows, offset, k)
    }

    /// Read a candidate node's fusion inputs — `(confidence, valid_from_micros,
    /// recency_defaulted)` — from its current version (Issue #3372). Mirrors the
    /// Rust-API `node_fusion_metadata`; when metadata cannot be loaded,
    /// `recency_defaulted` is set so the caller substitutes a **neutral**
    /// recency (never a maximum-recency boost).
    #[cfg(feature = "semantic-retrieval-fusion")]
    fn node_fusion_inputs(&self, version_id: VersionId) -> (Option<f64>, i64, bool) {
        match self.db.get_node_version_read_metadata(version_id) {
            Ok(Some((provenance, interval))) => (
                provenance.and_then(|p| p.confidence()),
                interval.valid_time().start().wallclock(),
                false,
            ),
            _ => (None, 0, true),
        }
    }

    // ========================================================================
    // Embedding generation & text semantic search (Issue #2906)
    //
    // Design A: all five tools are advertised and dispatched unconditionally.
    // The real work lives under `#[cfg(feature = "embeddings")]`; under
    // `#[cfg(not(feature = "embeddings"))]` each handler returns a structured
    // unavailable-feature error (mirroring how `handle_query` returns
    // `language_unavailable` when the `cypher` feature is off), so the tool
    // inventory is a single flat count regardless of feature selection.
    // ========================================================================

    /// Structured error returned by the embedding tools when the `embeddings`
    /// feature was not compiled into this build (Design A, Issue #2906).
    #[cfg(not(feature = "embeddings"))]
    fn embeddings_unavailable(&self) -> CallToolResult {
        self.error_result(
            McpError::new(
                McpErrorCode::FailedPrecondition,
                "Embedding generation is unavailable: this server was built without the \
                 `embeddings` feature. Rebuild with `--features embeddings` (and configure a \
                 model) to use embed_query, embed_text, semantic_search, \
                 create_node_with_embedding, and update_node_embedding.",
            )
            .details(json!({ "feature": "embeddings", "available": false })),
        )
        .into()
    }

    /// Run an embedding future to completion on the ambient multi-threaded
    /// Tokio runtime, bridging the synchronous MCP dispatch path to the async
    /// `embed_anything` API (Issue #2906).
    ///
    /// Returns `Err(CallToolResult)` — a structured `UNAVAILABLE` — instead of
    /// panicking when there is no current runtime or the runtime is
    /// single-threaded. `tokio::task::block_in_place` (which lets us block the
    /// current worker on the embedding future without stalling the whole
    /// runtime) is only legal on a **multi-thread** runtime worker; it panics on
    /// a current-thread runtime. That is exactly why the current-thread flavor
    /// is pre-checked here and short-circuited to `UNAVAILABLE` rather than
    /// allowed to reach `block_in_place`. The `aletheia-mcp` binary and
    /// `aletheia-server` both run on a multi-thread runtime, so the happy path
    /// always applies there.
    #[cfg(feature = "embeddings")]
    fn block_on_embedding<F>(&self, fut: F) -> ToolResult<F::Output>
    where
        F: std::future::Future,
    {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                Ok(tokio::task::block_in_place(move || handle.block_on(fut)))
            }
            _ => Err(self.error_result(McpError::new(
                McpErrorCode::Unavailable,
                "No multi-threaded async runtime is available to run embedding generation. \
                 Serve the MCP/HTTP surface on a multi-threaded Tokio runtime.",
            ))),
        }
    }

    /// The configured embedder, or a structured `FAILED_PRECONDITION` result
    /// when none has been set (Issue #2906).
    #[cfg(feature = "embeddings")]
    fn require_embedder(&self) -> ToolResult<Arc<crate::embeddings::Embedder>> {
        self.embedder.as_ref().map(Arc::clone).ok_or_else(|| {
            self.failed_precondition(
                "No embedding model is configured on this server. Configure one via \
                 AletheiaMcpServer::with_embedder (or the server's embedding-model option) \
                 before using the embedding tools.",
            )
        })
    }

    /// Embed a single string into one dense vector (Issue #2906).
    #[cfg(feature = "embeddings")]
    fn handle_embed_query(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_embed_query(req))
            .into_call_result()
    }

    fn run_embed_query(&self, req: EmbedQueryRequest) -> ToolResult<CallToolResult> {
        // Without the feature, the typed wrapper answers like the
        // feature-off dispatch handler.
        #[cfg(not(feature = "embeddings"))]
        {
            let _ = req;
            Err(self.embeddings_unavailable().into())
        }
        #[cfg(feature = "embeddings")]
        {
            self.check_embed_text_len("text", &req.text)?;
            let embedder = self.require_embedder()?;
            let embedding = self.embed_one(&req.text, embedder)?;
            let dim = embedding.len();
            Ok(self.success_json(json!({ "embedding": embedding, "dim": dim })))
        }
    }

    /// Refuse a text argument longer than [`MAX_EMBED_TEXT_BYTES`].
    #[cfg(feature = "embeddings")]
    fn check_embed_text_len(&self, field: &str, text: &str) -> ToolResult<()> {
        if text.len() <= MAX_EMBED_TEXT_BYTES {
            return Ok(());
        }
        Err(self.invalid_argument(&format!(
            "{field} exceeds the maximum of {MAX_EMBED_TEXT_BYTES} bytes (got {})",
            text.len()
        )))
    }

    /// Embed multiple texts with real chunk expansion (Issue #2906): each input
    /// document is split into contiguous character windows
    /// ([`split_text_into_chunks`]) and every chunk is embedded independently
    /// via [`process_chunks`](crate::embeddings::process_chunks), so a long
    /// document produces MULTIPLE embeddings rather than one truncated vector.
    /// Results are aligned to their source chunk through
    /// [`EmbedData`](crate::embeddings::EmbedData) (`.text`/`.metadata`), never
    /// a positional zip; `metadata` carries the originating `source_index` and
    /// `chunk_index`. `max_chunks` is a hard cap on the returned embeddings; the
    /// response sets `truncated: true` when the cap trims the expansion. A
    /// `max_chunks` of `0` is rejected as INVALID_ARGUMENT.
    #[cfg(feature = "embeddings")]
    fn handle_embed_text(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_embed_text(req))
            .into_call_result()
    }

    fn run_embed_text(&self, req: EmbedTextRequest) -> ToolResult<CallToolResult> {
        // Without the feature, the typed wrapper answers like the
        // feature-off dispatch handler.
        #[cfg(not(feature = "embeddings"))]
        {
            let _ = req;
            Err(self.embeddings_unavailable().into())
        }
        #[cfg(feature = "embeddings")]
        {
            if req.texts.is_empty() {
                return Err(self.invalid_argument("texts must contain at least one string"));
            }
            if req.texts.len() > MAX_EMBED_TEXTS {
                return Err(self.invalid_argument(&format!(
                    "texts exceeds the maximum of {} entries (got {})",
                    MAX_EMBED_TEXTS,
                    req.texts.len()
                )));
            }
            if let Some(oversized) = req.texts.iter().find(|t| t.len() > MAX_EMBED_TEXT_BYTES) {
                return Err(self.invalid_argument(&format!(
                    "a text entry exceeds the maximum of {} bytes (got {})",
                    MAX_EMBED_TEXT_BYTES,
                    oversized.len()
                )));
            }
            // A zero cap is a caller error: it can never return anything useful.
            if req.max_chunks == Some(0) {
                return Err(self.invalid_argument("max_chunks must be greater than zero"));
            }
            let chunk_cap = req
                .max_chunks
                .map_or(MAX_EMBED_CHUNKS, |m| m.min(MAX_EMBED_CHUNKS));
            let embedder = self.require_embedder()?;

            // Chunk-expand each input document into contiguous character windows,
            // preserving source alignment via metadata (never a positional zip).
            // Each chunk is embedded independently and re-aligned to its own
            // `EmbedData` below, so a long document yields MULTIPLE embeddings
            // instead of being silently truncated to one vector (Issue #2906 AC).
            let mut chunk_texts: Vec<String> = Vec::new();
            let mut chunk_meta: Vec<Option<std::collections::HashMap<String, String>>> = Vec::new();
            for (source_index, text) in req.texts.iter().enumerate() {
                for (chunk_index, chunk) in split_text_into_chunks(text, EMBED_CHUNK_SIZE_CHARS)
                    .into_iter()
                    .enumerate()
                {
                    let mut meta = std::collections::HashMap::new();
                    meta.insert("source_index".to_string(), source_index.to_string());
                    meta.insert("chunk_index".to_string(), chunk_index.to_string());
                    chunk_texts.push(chunk);
                    chunk_meta.push(Some(meta));
                }
            }
            // Honor `max_chunks` as a hard cap on the returned embeddings, and
            // disclose when the cap trimmed the expansion.
            let truncated = chunk_texts.len() > chunk_cap;
            if truncated {
                chunk_texts.truncate(chunk_cap);
                chunk_meta.truncate(chunk_cap);
            }

            let data = self
                .block_on_embedding(async move {
                    crate::embeddings::process_chunks(
                        &chunk_texts,
                        &chunk_meta,
                        &embedder,
                        None,
                        None,
                    )
                    .await
                })?
                .map_err(|e| {
                    // Do not leak upstream provider/model/path detail to the caller.
                    eprintln!("embed_text: embedding generation failed: {e}");
                    self.error_result(McpError::new(
                        McpErrorCode::Internal,
                        "embedding generation failed",
                    ))
                })?;

            // `process_chunks` returns a fresh `Arc<Vec<EmbedData>>` (refcount 1),
            // so `try_unwrap` recovers the owned vector without cloning.
            let data = Arc::try_unwrap(data).unwrap_or_else(|arc| arc.as_ref().clone());
            let chunks = crate::embeddings::embed_data_to_dense_iter(data, None)
                .map(|item| {
                    let dense = item.map_err(|e| {
                        self.failed_precondition(&format!(
                            "Configured embedding model produced an unsupported (non-dense) result: {e}"
                        ))
                    })?;
                    let dim = dense.embedding.len();
                    Ok(json!({
                        "text": dense.text,
                        "metadata": dense.metadata,
                        "embedding": dense.embedding,
                        "dim": dim,
                    }))
                })
                .collect::<ToolResult<Vec<_>>>()?;
            let count = chunks.len();
            Ok(self
                .success_json(json!({ "chunks": chunks, "count": count, "truncated": truncated })))
        }
    }

    /// Embed `query_text` and reuse the exact `find_similar` path so the
    /// response envelope is byte-identical (Issue #2906).
    #[cfg(feature = "embeddings")]
    fn handle_semantic_search(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_semantic_search(req))
            .into_call_result()
    }

    #[cfg(feature = "embeddings")]
    fn run_semantic_search(&self, req: SemanticSearchRequest) -> ToolResult<CallToolResult> {
        self.check_embed_text_len("query_text", &req.query_text)?;
        // Validate the target index up front (cheap, no model needed) so a
        // missing index is a clear FAILED_PRECONDITION even before embedding.
        if !self.db.is_vector_index_enabled_for(&req.property_name) {
            return Err(self.failed_precondition(&format!(
                "Vector index not enabled for property '{}'. Use enable_vector_index first.",
                req.property_name
            )));
        }
        let embedder = self.require_embedder()?;
        let embedding = self.embed_one(&req.query_text, embedder)?;
        // Dimension mismatch is a caller-fault INVALID_ARGUMENT.
        self.validate_embedding_dimensions(&embedding, &req.property_name)
            .map_err(|e| self.invalid_argument(&e))?;

        // Delegate to the exact find_similar handler with a rebuilt request so
        // the success envelope (results/score/temporal/#3220 elision/#3226
        // pagination) is byte-identical.
        let mut find_args = serde_json::Map::new();
        find_args.insert("property_name".to_string(), json!(req.property_name));
        find_args.insert("embedding".to_string(), json!(embedding));
        if let Some(k) = req.k {
            find_args.insert("k".to_string(), json!(k));
        }
        if let Some(offset) = req.offset {
            find_args.insert("offset".to_string(), json!(offset));
        }
        if let Some(include_vectors) = req.include_vectors {
            find_args.insert("include_vectors".to_string(), json!(include_vectors));
        }
        Ok(self.handle_find_similar(serde_json::Value::Object(find_args)))
    }

    /// Embed `text` and store it as a vector property on a new node, reusing
    /// the standard `create_node_with_options` write path (Issue #2906).
    #[cfg(feature = "embeddings")]
    fn handle_create_node_with_embedding(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_create_node_with_embedding(req))
            .into_call_result()
    }

    fn run_create_node_with_embedding(
        &self,
        req: CreateNodeWithEmbeddingRequest,
    ) -> ToolResult<CallToolResult> {
        // Without the feature, the typed wrapper answers like the
        // feature-off dispatch handler.
        #[cfg(not(feature = "embeddings"))]
        {
            let _ = req;
            Err(self.embeddings_unavailable().into())
        }
        #[cfg(feature = "embeddings")]
        {
            self.check_embed_text_len("text", &req.text)?;
            // Validate the properties before the model runs (Issue #3978).
            let base = match &req.properties {
                Some(p) => json_to_property_map(p).map_err(|e| self.property_map_error(e))?,
                None => PropertyMap::default(),
            };
            let embedder = self.require_embedder()?;
            let valid_from = self.parse_opt_timestamp("valid_time", &req.valid_time)?;
            let provenance = self.parse_opt_provenance(req.provenance)?;
            let embedding = self.embed_one(&req.text, embedder)?;

            // Attach the generated vector under `embedding_property`.
            let properties = base
                .builder()
                .try_insert_vector(&req.embedding_property, &embedding)
                .map_err(|e| self.invalid_argument(&format!("Invalid embedding property: {e}")))?
                .build();

            let mut options = crate::api::transaction::WriteRequestOptions::new();
            if let Some(valid_from) = valid_from {
                options = options.with_valid_from(valid_from);
            }
            if let Some(provenance) = provenance {
                options = options.with_provenance(provenance);
            }

            let node_id = self
                .db
                .create_node_with_options(&req.label, properties, options)
                .map_err(|e| self.db_error(e))?;
            // Write path returns the full vector it just wrote.
            self.written_node_response(node_id)
        }
    }

    /// Embed `text` and update ONLY the embedding property of an existing node,
    /// preserving all other properties (Issue #2906).
    ///
    /// The embedding is generated FIRST (a slow, network/CPU-bound step holding
    /// no snapshot or lock), then the read-merge-write runs inside a SINGLE
    /// [`write`](crate::db::AletheiaDB::write) transaction: the existing
    /// properties are re-read from the transaction's own snapshot and merged
    /// before the embedding is set.
    /// Doing the read and the write in one transaction closes the lost-update
    /// race — a concurrent writer that commits in the window is caught by
    /// commit-time conflict detection instead of being silently overwritten.
    #[cfg(feature = "embeddings")]
    fn handle_update_node_embedding(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_update_node_embedding(req))
            .into_call_result()
    }

    fn run_update_node_embedding(
        &self,
        req: UpdateNodeEmbeddingRequest,
    ) -> ToolResult<CallToolResult> {
        // Without the feature, the typed wrapper answers like the
        // feature-off dispatch handler.
        #[cfg(not(feature = "embeddings"))]
        {
            let _ = req;
            Err(self.embeddings_unavailable().into())
        }
        #[cfg(feature = "embeddings")]
        {
            /// Local error type bridging the property-builder failure (a caller
            /// fault) and storage errors through the `db.write` closure.
            enum UpdateEmbeddingError {
                Db(crate::core::error::Error),
                Vector(String),
            }
            impl From<crate::core::error::Error> for UpdateEmbeddingError {
                fn from(e: crate::core::error::Error) -> Self {
                    UpdateEmbeddingError::Db(e)
                }
            }

            self.check_embed_text_len("text", &req.text)?;
            let node_id = self.node_id_arg(req.node_id)?;
            let embedder = self.require_embedder()?;
            let valid_from = self.parse_opt_timestamp("valid_time", &req.valid_time)?;

            // Embed FIRST (slow, network/CPU-bound), holding no snapshot or lock,
            // so the transaction window below stays as short as possible.
            let embedding = self.embed_one(&req.text, embedder)?;

            // Stamp the authenticated principal (if any) onto the version.
            let provenance = self.parse_opt_provenance(None)?;

            // Read + merge + write inside ONE transaction so the merge sees the
            // transaction's own snapshot and commit-time conflict detection guards
            // against a concurrent writer being silently lost (Issue #2906 fix).
            let embedding_property = req.embedding_property;
            self.db
                .write(|tx| {
                    use crate::api::transaction::ReadOps;
                    let node = tx.get_node(node_id)?;
                    let properties = node
                        .properties
                        .builder()
                        .try_insert_vector(&embedding_property, &embedding)
                        .map_err(|e| {
                            UpdateEmbeddingError::Vector(format!("Invalid embedding property: {e}"))
                        })?
                        .build();

                    let mut options = crate::api::transaction::WriteRequestOptions::new();
                    if let Some(valid_from) = valid_from {
                        options = options.with_valid_from(valid_from);
                    }
                    if let Some(provenance) = provenance {
                        options = options.with_provenance(provenance);
                    }
                    tx.update_node_with_options(node_id, properties, options)?;
                    Ok::<(), UpdateEmbeddingError>(())
                })
                .map_err(|e| match e {
                    UpdateEmbeddingError::Vector(msg) => self.invalid_argument(&msg),
                    UpdateEmbeddingError::Db(e) => self.db_error(e),
                })?;
            // Write path returns the full vector it just wrote.
            self.written_node_response(node_id)
        }
    }

    /// Embed one text into a single dense vector, mapping upstream/non-dense
    /// failures to structured error results (Issue #2906 shared helper).
    #[cfg(feature = "embeddings")]
    fn embed_one(
        &self,
        text: &str,
        embedder: Arc<crate::embeddings::Embedder>,
    ) -> ToolResult<Vec<f32>> {
        let owned = text.to_string();
        let embedded = self.block_on_embedding(async move {
            crate::embeddings::embed_query(&[owned.as_str()], embedder.as_ref(), None).await
        })?;
        let data = embedded.map_err(|e| {
            // Do not leak upstream provider/model/path detail to the caller.
            eprintln!("embed_one: embedding generation failed: {e}");
            self.error_result(McpError::new(
                McpErrorCode::Internal,
                "embedding generation failed",
            ))
        })?;
        match crate::embeddings::to_dense_iter(data.into_iter().map(|d| d.embedding), Some(1))
            .next()
        {
            Some(Ok(v)) => Ok(v),
            Some(Err(e)) => Err(self.failed_precondition(&format!(
                "Configured embedding model produced an unsupported (non-dense) result: {e}"
            ))),
            None => Err(self.error_result(McpError::new(
                McpErrorCode::Internal,
                "Embedding model returned no result",
            ))),
        }
    }

    // Feature-off variants: return the structured unavailable-feature error.

    #[cfg(not(feature = "embeddings"))]
    fn handle_embed_query(&self, _args: serde_json::Value) -> CallToolResult {
        self.embeddings_unavailable()
    }

    #[cfg(not(feature = "embeddings"))]
    fn handle_embed_text(&self, _args: serde_json::Value) -> CallToolResult {
        self.embeddings_unavailable()
    }

    #[cfg(not(feature = "embeddings"))]
    fn handle_semantic_search(&self, _args: serde_json::Value) -> CallToolResult {
        self.embeddings_unavailable()
    }

    #[cfg(not(feature = "embeddings"))]
    fn handle_create_node_with_embedding(&self, _args: serde_json::Value) -> CallToolResult {
        self.embeddings_unavailable()
    }

    #[cfg(not(feature = "embeddings"))]
    fn handle_update_node_embedding(&self, _args: serde_json::Value) -> CallToolResult {
        self.embeddings_unavailable()
    }

    fn handle_enable_vector_index(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_enable_vector_index(req))
            .into_call_result()
    }

    fn run_enable_vector_index(&self, req: EnableVectorIndexRequest) -> ToolResult<CallToolResult> {
        let distance_metric = match req.distance_metric.as_deref().unwrap_or("cosine") {
            "euclidean" => DistanceMetric::Euclidean,
            "dot" | "dot_product" => DistanceMetric::DotProduct,
            _ => DistanceMetric::Cosine,
        };

        let config = HnswConfig::new(req.dimensions, distance_metric);
        self.db
            .enable_vector_index(&req.property_name, config)
            .map_err(|e| self.db_error(e))?;
        Ok(self.success_json(json!({
            "success": true,
            "property_name": req.property_name,
            "dimensions": req.dimensions,
            "distance_metric": req.distance_metric.unwrap_or_else(|| "cosine".to_string())
        })))
    }

    fn handle_list_vector_indexes(&self, _args: serde_json::Value) -> CallToolResult {
        self.run_list_vector_indexes()
    }

    fn run_list_vector_indexes(&self) -> CallToolResult {
        let index_list: Vec<serde_json::Value> = self
            .db
            .list_vector_indexes()
            .into_iter()
            .map(|info| {
                json!({
                    "property_name": info.property_name,
                    "dimensions": info.dimensions,
                    "distance_metric": format!("{:?}", info.distance_metric)
                })
            })
            .collect();
        self.success_json(json!({
            "indexes": index_list,
            "count": index_list.len()
        }))
    }

    fn handle_enable_property_index(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_enable_property_index(&req))
            .into_call_result()
    }

    fn run_enable_property_index(
        &self,
        req: &EnablePropertyIndexRequest,
    ) -> ToolResult<CallToolResult> {
        let builder = self.db.property_index(&req.label, &req.property);
        match req.kind {
            PropertyIndexKindArg::Equality => builder.enable(),
            PropertyIndexKindArg::Ordered => builder.ordered().enable(),
        }
        .map_err(|e| self.db_error(e))?;
        Ok(self.success_json(json!({
            "success": true,
            "label": req.label,
            "property": req.property,
            "kind": req.kind
        })))
    }

    fn handle_drop_property_index(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_drop_property_index(&req))
            .into_call_result()
    }

    fn run_drop_property_index(
        &self,
        req: &DropPropertyIndexRequest,
    ) -> ToolResult<CallToolResult> {
        self.db
            .drop_property_index(&req.label, &req.property)
            .map_err(|e| self.db_error(e))?;
        Ok(self.success_json(json!({
            "success": true,
            "label": req.label,
            "property": req.property
        })))
    }

    fn handle_list_property_indexes(&self, _args: serde_json::Value) -> CallToolResult {
        self.run_list_property_indexes()
    }

    fn run_list_property_indexes(&self) -> CallToolResult {
        let mut indexes = self.db.list_property_indexes();
        indexes.sort_by(|a, b| (&a.label, &a.property).cmp(&(&b.label, &b.property)));
        let list: Vec<serde_json::Value> = indexes
            .into_iter()
            .map(|index| {
                json!({
                    "label": index.label,
                    "property": index.property,
                    "kind": index.kind.as_str()
                })
            })
            .collect();
        self.success_json(json!({
            "indexes": list,
            "count": list.len()
        }))
    }

    fn handle_enable_unique_constraint(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_enable_unique_constraint(req))
            .into_call_result()
    }

    fn run_enable_unique_constraint(
        &self,
        req: EnableUniqueConstraintRequest,
    ) -> ToolResult<CallToolResult> {
        self.db
            .unique_constraint(&req.label, &req.property)
            .enable()
            .map_err(|e| self.db_error(e))?;
        Ok(self.success_json(json!({
            "success": true,
            "label": req.label,
            "property": req.property
        })))
    }

    fn handle_list_unique_constraints(&self, _args: serde_json::Value) -> CallToolResult {
        self.run_list_unique_constraints()
    }

    fn run_list_unique_constraints(&self) -> CallToolResult {
        let constraints = self.db.list_unique_constraints();
        let list: Vec<serde_json::Value> = constraints
            .into_iter()
            .map(|(label, property)| json!({ "label": label, "property": property }))
            .collect();
        self.success_json(json!({
            "constraints": list,
            "count": list.len()
        }))
    }

    fn handle_get_node_at_time(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_get_node_at_time(req))
            .into_call_result()
    }

    fn run_get_node_at_time(&self, req: GetNodeAtTimeRequest) -> ToolResult<CallToolResult> {
        let node_id = self.node_id_arg(req.node_id)?;
        let valid_time = self.timestamp_arg(&req.valid_time)?;
        let tx_time = self.tx_time_arg(req.transaction_time.as_deref())?;

        // Issue #3349: reconstruct at the coordinate first, then filter by the
        // (immutable) namespace scope; out of scope ⇒ NOT_FOUND. Omitted ⇒ the
        // `default` namespace only (isolated-by-default, #3349 FIX2); `all`
        // imposes no filter.
        let scope = self.parse_opt_scope(&req.namespace)?.unwrap_or_default();
        let node = match &scope {
            crate::core::namespace::NamespaceScope::All => {
                self.db.get_node_at_time(node_id, valid_time, tx_time)
            }
            scope => self
                .db
                .get_node_at_time_scoped(node_id, valid_time, tx_time, scope),
        }
        .map_err(|e| {
            self.at_time_error(
                e,
                AtTimeTarget::Node(node_id),
                &scope,
                RequestedTime {
                    valid_time: &req.valid_time,
                    transaction_time: req.transaction_time.as_deref().unwrap_or("now"),
                },
            )
        })?;

        self.success_page(
            json!({
                "valid_time": req.valid_time,
                "transaction_time": Self::format_tx_time_response(req.transaction_time)
            }),
            "node",
            &self.node_to_response(&node, true, time::now()),
        )
    }

    fn handle_get_edge_at_time(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_get_edge_at_time(req))
            .into_call_result()
    }

    fn run_get_edge_at_time(&self, req: GetEdgeAtTimeRequest) -> ToolResult<CallToolResult> {
        let edge_id = self.edge_id_arg(req.edge_id)?;
        let valid_time = self.timestamp_arg(&req.valid_time)?;
        let tx_time = self.tx_time_arg(req.transaction_time.as_deref())?;

        // Issue #3349: reconstruct then filter by the (immutable) namespace
        // scope. Omitted ⇒ the `default` namespace only (isolated-by-default,
        // #3349 FIX2); `all` imposes no filter.
        let scope = self.parse_opt_scope(&req.namespace)?.unwrap_or_default();
        let edge = match &scope {
            crate::core::namespace::NamespaceScope::All => {
                self.db.get_edge_at_time(edge_id, valid_time, tx_time)
            }
            scope => self
                .db
                .get_edge_at_time_scoped(edge_id, valid_time, tx_time, scope),
        }
        .map_err(|e| {
            self.at_time_error(
                e,
                AtTimeTarget::Edge(edge_id),
                &scope,
                RequestedTime {
                    valid_time: &req.valid_time,
                    transaction_time: req.transaction_time.as_deref().unwrap_or("now"),
                },
            )
        })?;

        self.success_page(
            json!({
                "valid_time": req.valid_time,
                "transaction_time": Self::format_tx_time_response(req.transaction_time)
            }),
            "edge",
            &self.edge_to_response(&edge, true, time::now()),
        )
    }

    /// Cursor-mode `find_nodes_at_time` (Issue #3360): snapshot-anchored keyset
    /// paging. The snapshot is the caller's requested `(valid_time,
    /// transaction_time)`, with a transaction time ahead of now lowered to now
    /// (Issue #4225); continuation just seeks by node id past the last returned.
    fn run_find_nodes_at_time_cursor(
        &self,
        args: &serde_json::Value,
    ) -> ToolResult<CallToolResult> {
        let now = time::now();

        if let Some(token) = args.get("cursor").and_then(|v| v.as_str()) {
            return self.resume_node_cursor("find_nodes_at_time", token, now);
        }

        // First page: validate filter combo and pin the requested coordinate.
        let label = Self::arg_str(args, "label").unwrap_or_default();
        let property_key = Self::arg_str(args, "property_key");
        let property_value = Self::arg_value(args, "property_value");
        if property_key.is_some() != property_value.is_some() {
            return Err(self.invalid_argument(
                "Both 'property_key' and 'property_value' are required together",
            ));
        }
        let valid_time_str = Self::arg_str(args, "valid_time").unwrap_or_default();
        let valid_time = self
            .parse_timestamp(&valid_time_str)
            .map_err(|e| self.invalid_argument(&format!("Invalid valid_time: {e}")))?;
        let tx_time = self
            .parse_optional_tx_time(Self::arg_str(args, "transaction_time").as_deref())
            .map_err(|e| self.invalid_argument(&format!("Invalid transaction_time: {e}")))?;
        let snapshot = self.cursor_snapshot(Some((valid_time, tx_time)))?;
        self.first_node_cursor_page(
            CursorPage::first("find_nodes_at_time", args, snapshot),
            self.arg_parallel(args)?,
            &label,
            &property_key,
            &property_value,
            now,
        )
    }

    /// Find nodes by label (and optional exact property match) as of a
    /// bi-temporal point (Issue #3236).
    ///
    /// Validation mirrors `handle_list_nodes` (both-or-neither property
    /// filter, same limit/offset clamps); the temporal reconstruction is
    /// delegated to `AletheiaDB::find_nodes_at_time` /
    /// `find_nodes_by_property_at`, which reconstruct each candidate from
    /// the historical version visible at the queried coordinate -- so nodes
    /// deleted from current state are still found when both dimensions
    /// anchor before the deletion. The candidate set is capped at the same
    /// `max_schema_as_of_entities` limit bi-temporal `get_schema` uses; when
    /// truncated, the response discloses it via `sampled: true` and
    /// `total_matching`/`has_more` count matches within the sampled
    /// candidate set only.
    fn handle_find_nodes_at_time(&self, args: serde_json::Value) -> CallToolResult {
        // Snapshot-anchored cursor paging (Issue #3360); offset paging below
        // is unchanged for backward compatibility.
        if Self::cursor_requested(&args) {
            // Issue #3349: a narrowing namespace scope does not compose with the
            // #3360 cursor path in v1 — fail closed.
            if let Err(result) = self.reject_unsupported_scope(
                &args.get("namespace").cloned(),
                "namespace scope does not compose with cursor paging (use_cursor) in v1; use \
                 offset/limit paging with the scope instead, or \"all\".",
            ) {
                return result.into();
            }
            return self.run_find_nodes_at_time_cursor(&args).into_call_result();
        }

        self.parse_args(args)
            .and_then(|req| self.run_find_nodes_at_time(req))
            .into_call_result()
    }

    /// Offset-paged `find_nodes_at_time` on a typed request (the cursor path
    /// is dispatched by [`Self::handle_find_nodes_at_time`] before this runs).
    fn run_find_nodes_at_time(&self, req: FindNodesAtTimeRequest) -> ToolResult<CallToolResult> {
        // Issue #3349 (FIX2): an omitted scope resolves to the `default`
        // namespace only (isolated-by-default) and routes each candidate
        // (reconstructed at the coordinate) through the immutable namespace
        // filter, exactly like an explicit narrowing scope. For a pre-namespace
        // database (all data is `default`) the candidate set is unchanged. Only
        // the `all` selector falls through unscoped.
        let scope = self.parse_opt_scope(&req.namespace)?.unwrap_or_default();
        let scope = if matches!(scope, crate::core::namespace::NamespaceScope::All) {
            None
        } else {
            Some(scope)
        };

        // Validate property filter: both key and value are required together
        // (mirroring list_nodes).
        if req.property_key.is_some() != req.property_value.is_some() {
            return Err(self.invalid_argument(
                "Both 'property_key' and 'property_value' are required together",
            ));
        }

        let valid_time = self
            .parse_timestamp(&req.valid_time)
            .map_err(|e| self.invalid_argument(&format!("Invalid valid_time: {e}")))?;
        let tx_time = self
            .parse_optional_tx_time(req.transaction_time.as_deref())
            .map_err(|e| self.invalid_argument(&format!("Invalid transaction_time: {e}")))?;

        // Apply resource limits exactly like list_nodes: a page must be able
        // to carry a continuation cursor, so the limit is at least 1.
        let limit = req
            .limit
            .unwrap_or(DEFAULT_RESULT_LIMIT)
            .clamp(1, MAX_RESULT_LIMIT);
        let offset = req.offset.unwrap_or(0).min(MAX_PAGINATION_OFFSET);

        let matches =
            if let (Some(prop_key), Some(prop_val)) = (&req.property_key, &req.property_value) {
                let property_value = self.property_value_arg(prop_val)?;
                match &scope {
                    Some(scope) => self.db.find_nodes_by_property_at_scoped(
                        &req.label,
                        prop_key,
                        &property_value,
                        valid_time,
                        tx_time,
                        scope,
                    ),
                    None => self.db.find_nodes_by_property_at(
                        &req.label,
                        prop_key,
                        &property_value,
                        valid_time,
                        tx_time,
                    ),
                }
            } else {
                match &scope {
                    Some(scope) => self
                        .db
                        .find_nodes_at_time_scoped(&req.label, valid_time, tx_time, scope),
                    None => self.db.find_nodes_at_time(&req.label, valid_time, tx_time),
                }
            }
            .map_err(|e| self.db_error(e))?;

        // The matching set is already materialized (sorted by node id for
        // stable pagination), so the total is cheap to report and `has_more`
        // is exact *within the candidate set*. When `sampled` is true the
        // candidate enumeration was truncated at the configured cap, so
        // `total_matching` is honest only about the sampled candidates -- the
        // flag discloses that.
        let sampled = matches.sampled;
        let matches = matches.nodes;
        let total_matching = matches.len();
        let include_vectors = req.include_vectors.unwrap_or(false);
        // One request-scoped wallclock for every entity in the response
        // (Issue #3391).
        let now = time::now();
        let nodes: Vec<NodeResponse> = matches
            .iter()
            .skip(offset)
            .take(limit)
            .map(|node| self.node_to_response(node, include_vectors, now))
            .collect();

        let has_more = offset.saturating_add(limit) < total_matching;
        let mut response = json!({
            "count": nodes.len(),
            "offset": offset,
            "limit": limit,
            // Candidate-set truncation disclosure, mirroring get_schema's
            // `sampled` (same underlying cap).
            "sampled": sampled,
            // The resolved coordinate this answer holds at -- the omitted
            // transaction_time resolves to a concrete "now".
            "valid_time": Self::format_timestamp_rfc3339(valid_time),
            "transaction_time": Self::format_timestamp_rfc3339(tx_time),
        });
        Self::attach_completeness(&mut response, offset, limit, has_more, Some(total_matching));
        let mut result = self.success_page(response, "nodes", &nodes)?;
        ReadPoints::at(Some((valid_time, tx_time))).attach_to(&mut result);
        Ok(result)
    }

    fn handle_list_changes(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_list_changes(req))
            .into_call_result()
    }

    fn run_list_changes(&self, req: ListChangesRequest) -> ToolResult<CallToolResult> {
        let tx_from = self
            .parse_timestamp(&req.tx_from)
            .map_err(|e| self.invalid_argument(&format!("Invalid tx_from: {e}")))?;
        let tx_to = self
            .parse_timestamp(&req.tx_to)
            .map_err(|e| self.invalid_argument(&format!("Invalid tx_to: {e}")))?;
        let valid_from = self.parse_opt_timestamp("valid_from", &req.valid_from)?;
        let valid_to = self.parse_opt_timestamp("valid_to", &req.valid_to)?;

        // A page must be able to carry a continuation cursor, so the limit is at least 1.
        let limit = req
            .limit
            .unwrap_or(DEFAULT_RESULT_LIMIT)
            .clamp(1, MAX_RESULT_LIMIT);

        let query = ChangeFeedQuery {
            tx_from,
            tx_to,
            valid_from,
            valid_to,
            label: req.label,
            limit,
            cursor: req.cursor,
        };

        let page = self.db.list_changes(&query).map_err(|e| self.db_error(e))?;
        let changes: Vec<ChangeRow<'_>> = page.changes.iter().map(ChangeRow::from).collect();
        self.success_page(
            json!({
                "count": changes.len(),
                "next_cursor": page.next_cursor,
            }),
            "changes",
            &changes,
        )
    }

    /// Build the `await_changes` success envelope from a set of changes plus the
    /// resume/timeout/has-more signals.
    fn await_changes_success(
        &self,
        changes: &[crate::core::ChangeRecord],
        resume_token: Option<String>,
        timed_out: bool,
        has_more: bool,
    ) -> CallToolResult {
        let rows: Vec<ChangeRow<'_>> = changes.iter().map(ChangeRow::from).collect();
        self.success_page(
            json!({
                "count": rows.len(),
                "resume_token": resume_token,
                "timed_out": timed_out,
                "has_more": has_more,
            }),
            "changes",
            &rows,
        )
        .into_call_result()
    }

    /// Parse the request's `change_types` strings into [`ChangeType`]s, returning
    /// the offending token's error message for any unrecognized value (the
    /// caller wraps it in a structured `INVALID_ARGUMENT`). Returns a small `Err`
    /// (`String`) rather than a `CallToolResult` to keep the `Result` compact.
    fn parse_change_types(raw: &[String]) -> Result<Vec<ChangeType>, String> {
        raw.iter()
            .map(|s| match s.as_str() {
                "created" => Ok(ChangeType::Created),
                "modified" => Ok(ChangeType::Modified),
                "deleted" => Ok(ChangeType::Deleted),
                other => Err(format!(
                    "Invalid change_type '{other}': expected one of created, modified, deleted"
                )),
            })
            .collect()
    }

    /// Long-poll for the next committed changes (the push changefeed's blocking
    /// surface, Issue #3375).
    ///
    /// Stateless per call: subscribe (capturing the committed frontier so no
    /// change between catch-up and blocking is lost), optionally catch up from a
    /// prior `from_token` via `list_changes` (returning immediately if any change
    /// already exists), otherwise block up to the clamped `timeout_ms`. Error
    /// mappings (Issue #3234): a lagged subscription → retriable
    /// `RESOURCE_EXHAUSTED` with `details.resume_token`; a subscribe cap breach →
    /// retriable `UNAVAILABLE`; a malformed `from_token` → `INVALID_ARGUMENT`.
    ///
    /// This synchronous entry is now reached only via `dispatch_tool`
    /// (embedded / programmatic / test callers): the native MCP `call_tool`
    /// seam intercepts `await_changes` and routes it through the event-driven
    /// [`Self::dispatch_await_changes_async`] instead (Issue #3673), so the
    /// `block_in_place` worker bridge below no longer runs on the live MCP
    /// server surface.
    fn handle_await_changes(
        &self,
        args: serde_json::Value,
        principal_override: Option<String>,
    ) -> CallToolResult {
        match self.parse_args(args) {
            Ok(req) => self.run_await_changes(req, principal_override),
            Err(e) => e.into(),
        }
    }

    fn run_await_changes(
        &self,
        req: AwaitChangesRequest,
        principal_override: Option<String>,
    ) -> CallToolResult {
        match self.await_changes_prelude(req, principal_override) {
            Err(e) => e.into(),
            Ok(AwaitChangesStep::Immediate(result)) => *result,
            Ok(AwaitChangesStep::Block { sub, timeout }) => {
                // Synchronous Condvar long-poll for embedded/programmatic callers
                // (and any non-`call_tool` sync dispatch). SAFETY/why:
                // `recv_timeout` parks this worker for up to 60s. On a multi-thread
                // Tokio runtime, run it inside `block_in_place` so Tokio can spin up
                // a replacement worker; on a current-thread runtime or with no
                // runtime (embedded/programmatic callers) `block_in_place` would
                // panic, so call inline. The event-driven native `call_tool` and
                // HTTP `/changes/await` paths instead use the async
                // [`Self::dispatch_await_changes_async`] wait, which pins no worker
                // and releases promptly on client disconnect (Issue #3673).
                let recv_result = match tokio::runtime::Handle::try_current() {
                    Ok(handle)
                        if handle.runtime_flavor()
                            == tokio::runtime::RuntimeFlavor::MultiThread =>
                    {
                        tokio::task::block_in_place(|| sub.recv_timeout(timeout))
                    }
                    _ => sub.recv_timeout(timeout),
                };
                self.finish_await_recv(&sub, recv_result)
            }
        }
    }

    /// Event-driven async counterpart to [`handle_await_changes`] (Issue #3673).
    ///
    /// Runs the identical subscribe + catch-up prelude, then — for the blocking
    /// leg — awaits [`Subscription::recv_async`] instead of parking a worker on
    /// the synchronous `recv_timeout`. Because the wait is a suspended future, N
    /// concurrent long-polls pin **zero** worker threads (fixing the AC(a)
    /// `block_in_place` pin), and dropping this future on client disconnect drops
    /// the `Subscription` immediately, freeing its per-principal slot without
    /// waiting out the timeout. Used by the native MCP `call_tool` seam and the
    /// HTTP `/changes/await` projection.
    pub(crate) async fn dispatch_await_changes_async(
        &self,
        args: serde_json::Value,
        principal_override: Option<String>,
    ) -> CallToolResult {
        match self.parse_args(args) {
            Ok(req) => self.run_await_changes_async(req, principal_override).await,
            Err(e) => e.into(),
        }
    }

    async fn run_await_changes_async(
        &self,
        req: AwaitChangesRequest,
        principal_override: Option<String>,
    ) -> CallToolResult {
        match self.await_changes_prelude(req, principal_override) {
            Err(e) => e.into(),
            Ok(AwaitChangesStep::Immediate(result)) => *result,
            Ok(AwaitChangesStep::Block { sub, timeout }) => {
                let recv_result = sub.recv_async(timeout).await;
                self.finish_await_recv(&sub, recv_result)
            }
        }
    }

    /// Check the session key again after an `await_changes` wait.
    ///
    /// The tool call was authorized when it started, but the wait can last up
    /// to 60s. If the key was revoked meanwhile, the caller gets the uniform
    /// `UNAUTHENTICATED` error instead of changes committed after the
    /// revocation ("revocation is immediate", `security-quickstart.md`).
    fn reauthorize_after_wait(&self, result: CallToolResult) -> CallToolResult {
        match self.auth.authorize_tool("await_changes") {
            Ok(()) => result,
            Err(err) => self.error_result(err).into(),
        }
    }

    /// The synchronous prelude shared by [`handle_await_changes`] (sync Condvar
    /// wait) and [`dispatch_await_changes_async`] (event-driven Notify wait),
    /// Issue #3673: it resolves the principal bucket, builds the filter,
    /// subscribes (capturing the frontier), and runs the optional catch-up — all
    /// fast, non-blocking work — returning either an [`AwaitChangesStep::Immediate`]
    /// result or a live [`Subscription`] to wait on. Factoring it out guarantees
    /// both surfaces run byte-identical subscribe/catch-up logic and differ ONLY
    /// in how they wait, so delivery semantics stay unchanged (AC c).
    fn await_changes_prelude(
        &self,
        req: AwaitChangesRequest,
        principal_override: Option<String>,
    ) -> ToolResult<AwaitChangesStep> {
        // Resolve the per-principal quota bucket (Issue #3678): the surface-supplied
        // override (HTTP route), else the authenticated MCP session principal, else
        // the shared "anonymous" bucket — so every surface enforces the quota and no
        // single (even anonymous) caller can exhaust the global cap and starve others.
        let principal_key = principal_override
            .or_else(|| self.session_principal().map(|p| p.id))
            .unwrap_or_else(|| "anonymous".to_string());

        // Build the change filter (label/type/change-type dimensions).
        let mut filter = ChangeFilter::all();
        if let Some(labels) = &req.node_labels {
            filter = filter.with_node_labels(labels.iter().cloned());
        }
        if let Some(types) = &req.edge_types {
            filter = filter.with_edge_types(types.iter().cloned());
        }
        if let Some(change_types) = &req.change_types {
            let parsed = Self::parse_change_types(change_types)
                .map_err(|msg| self.invalid_argument(&msg))?;
            filter = filter.with_change_types(parsed);
        }

        // Namespace scope (Issue #3349, PR3c). An omitted scope resolves to the
        // `default` namespace only (isolated-by-default, mirroring the PR3a read
        // tools) via `.unwrap_or_default()`; `"all"` imposes no namespace filter.
        // A malformed / empty scope is a structured INVALID_ARGUMENT (never a
        // silently-unscoped subscription).
        let scope = self.parse_opt_scope(&req.namespace)?.unwrap_or_default();
        filter = filter.with_namespace_scope(scope);

        let limit = req
            .limit
            .unwrap_or(DEFAULT_RESULT_LIMIT)
            .clamp(1, MAX_RESULT_LIMIT);

        // Subscribe FIRST. When this returns, every commit is either visible to
        // the catch-up read below or will be buffered in the subscription, so
        // the catch-up→block handoff is gap-free (Issue #4063). Clone the filter into the
        // subscription so the handler retains a copy to post-filter the catch-up
        // page with (the blocking leg is filtered by the subscription itself, so
        // the catch-up leg must apply the SAME predicate — Fix 1).
        let sub = self
            .db
            .subscribe_changes_for_principal(Some(&principal_key), filter.clone())
            .map_err(|e| {
                // A per-principal quota breach (Issue #3678) falls through to
                // `db_error`, which classifies it as a retriable RESOURCE_EXHAUSTED
                // with `details {principal, current, limit}`. A GLOBAL cap breach is
                // transient (another consumer may disconnect): override the default
                // FAILED_PRECONDITION with a retriable UNAVAILABLE carrying the
                // capacity metadata.
                if let crate::core::error::Error::Storage(
                    crate::core::error::StorageError::CapacityExceeded {
                        resource,
                        current,
                        limit,
                    },
                ) = &e
                {
                    return self.error_result(
                        McpError::new(McpErrorCode::Unavailable, e.to_string())
                            .retriable(true)
                            .details(json!({
                                "resource": resource,
                                "current": current,
                                "limit": limit,
                            })),
                    );
                }
                self.db_error(e)
            })?;

        // Catch-up path: if the caller has a resume token, pull everything
        // committed strictly after it via the durable `list_changes` feed and
        // return immediately when anything is available.
        if let Some(token) = req.from_token.as_deref() {
            let decoded = ChangeCursor::decode(token).map_err(|_| {
                self.invalid_argument("Invalid from_token: malformed continuation token")
            })?;
            let query = ChangeFeedQuery {
                tx_from: Timestamp::from(decoded.tx_wallclock),
                // Not `time::now()`: a commit timestamp can be at or ahead of
                // the wallclock, and a commit left out here is not in `sub`
                // either (Issue #4063).
                tx_to: TIMESTAMP_MAX,
                valid_from: None,
                valid_to: None,
                label: None,
                limit,
                cursor: Some(token.to_string()),
            };
            let page = self.db.list_changes(&query).map_err(|e| self.db_error(e))?;
            // The window scanned rows: post-filter them with the SAME
            // ChangeFilter the blocking leg's subscription applies, so a
            // filtered subscription's resume path never returns non-matching
            // changes (Fix 1). The resume token is the last SCANNED cursor
            // (page.next_cursor, or the last scanned row's cursor when the scan
            // reached the window's end) — NOT the last matching row — so a page
            // that filters down to nothing still advances the caller past every
            // scanned row (no re-scan/stall). An empty page falls through to
            // block.
            if !page.changes.is_empty() {
                let filtered: Vec<crate::core::ChangeRecord> = page
                    .changes
                    .iter()
                    .filter(|r| filter.matches(r))
                    .cloned()
                    .collect();
                let resume = page
                    .next_cursor
                    .clone()
                    .or_else(|| page.changes.last().map(|r| r.cursor().encode()));
                return Ok(AwaitChangesStep::Immediate(Box::new(
                    self.await_changes_success(
                        &filtered,
                        resume,
                        false,
                        page.next_cursor.is_some(),
                    ),
                )));
            }
        }

        // Block for the next change up to the clamped timeout (default 25s, hard
        // cap 60s). `recv_*(0)` returns instantly (Ok(empty)).
        let timeout_ms = req.timeout_ms.unwrap_or(25_000).min(60_000);
        let timeout = std::time::Duration::from_millis(timeout_ms);
        Ok(AwaitChangesStep::Block { sub, timeout })
    }

    /// Format a completed `recv` (sync `recv_timeout` or async `recv_async`) into
    /// the `await_changes` response envelope, Issue #3673 — shared by both wait
    /// paths so they return a byte-identical result and only the wait mechanism
    /// differs.
    fn finish_await_recv(
        &self,
        sub: &Subscription,
        recv_result: std::result::Result<Vec<crate::core::ChangeRecord>, RecvError>,
    ) -> CallToolResult {
        match recv_result {
            Ok(recs) if !recs.is_empty() => {
                let resume = recs.last().map(|r| r.cursor().encode());
                self.await_changes_success(&recs, resume, false, false)
            }
            Ok(_) => {
                // Timed out with nothing buffered: an honest empty result plus a
                // resume anchor (the subscribe-time baseline if nothing drained).
                self.await_changes_success(&[], sub.resume_token(), true, false)
            }
            Err(RecvError::Lagged { resume_token }) => {
                let details = match &resume_token {
                    Some(tok) => json!({ "reason": "changefeed_lagged", "resume_token": tok }),
                    None => json!({ "reason": "changefeed_lagged" }),
                };
                self.error_result(
                    McpError::new(
                        McpErrorCode::ResourceExhausted,
                        "The changefeed subscription lagged and was disconnected; resume \
                         losslessly by calling list_changes with the provided resume_token.",
                    )
                    .retriable(true)
                    .details(details),
                )
                .into()
            }
        }
    }

    // ============================================================================
    // Phase 11: Independent Dimension Temporal Queries & Version History
    // ============================================================================

    fn handle_get_node_at_valid_time(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_get_node_at_valid_time(req))
            .into_call_result()
    }

    fn run_get_node_at_valid_time(
        &self,
        req: GetNodeAtValidTimeRequest,
    ) -> ToolResult<CallToolResult> {
        let node_id = self.node_id_arg(req.node_id)?;
        let valid_time = self.timestamp_arg(&req.valid_time)?;
        let node = self
            .db
            .get_node_at_valid_time(node_id, valid_time)
            .map_err(|e| {
                self.at_time_error(
                    e,
                    AtTimeTarget::Node(node_id),
                    &crate::core::namespace::NamespaceScope::All,
                    RequestedTime {
                        valid_time: &req.valid_time,
                        transaction_time: "now",
                    },
                )
            })?;
        self.success_page(
            json!({
                "valid_time": req.valid_time
            }),
            "node",
            &self.node_to_response(&node, true, time::now()),
        )
    }

    fn handle_get_node_at_transaction_time(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_get_node_at_transaction_time(req))
            .into_call_result()
    }

    fn run_get_node_at_transaction_time(
        &self,
        req: GetNodeAtTransactionTimeRequest,
    ) -> ToolResult<CallToolResult> {
        let node_id = self.node_id_arg(req.node_id)?;
        let tx_time = self.timestamp_arg(&req.transaction_time)?;
        let node = self
            .db
            .get_node_at_transaction_time(node_id, tx_time)
            .map_err(|e| {
                self.at_time_error(
                    e,
                    AtTimeTarget::Node(node_id),
                    &crate::core::namespace::NamespaceScope::All,
                    RequestedTime {
                        valid_time: "now",
                        transaction_time: &req.transaction_time,
                    },
                )
            })?;
        self.success_page(
            json!({
                "transaction_time": req.transaction_time
            }),
            "node",
            &self.node_to_response(&node, true, time::now()),
        )
    }

    fn handle_get_node_history(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_get_node_history(req))
            .into_call_result()
    }

    fn run_get_node_history(&self, req: GetNodeHistoryRequest) -> ToolResult<CallToolResult> {
        let node_id = self.node_id_arg(req.node_id)?;
        let history = self
            .db
            .get_node_history(node_id)
            .map_err(|e| self.db_error(e))?;
        let versions: Vec<_> = history
            .versions
            .iter()
            .map(|v| self.version_row(v))
            .collect();
        self.success_page(
            Self::history_fields("node_id", req.node_id, &history.versions),
            "versions",
            &versions,
        )
    }

    fn handle_diff_node_versions(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_diff_node_versions(req))
            .into_call_result()
    }

    fn run_diff_node_versions(&self, req: DiffNodeVersionsRequest) -> ToolResult<CallToolResult> {
        let node_id = self.node_id_arg(req.node_id)?;
        let from_version = self.version_id_arg(req.from_version)?;
        let to_version = self.version_id_arg(req.to_version)?;
        let diff = self
            .db
            .diff_node_versions(node_id, from_version, to_version)
            .map_err(|e| {
                let hint = self.db.get_node_history(node_id).ok().and_then(|history| {
                    version_id_hint::unknown_version(
                        EntityKind::Node,
                        node_id.as_u64(),
                        &history,
                        from_version,
                        to_version,
                    )
                });
                hint.map_or_else(|| self.db_error(e), |hint| self.error_result(hint))
            })?;
        Ok(self.success_json(self.version_diff_to_response(&diff)))
    }

    fn handle_get_edge_at_valid_time(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_get_edge_at_valid_time(req))
            .into_call_result()
    }

    fn run_get_edge_at_valid_time(
        &self,
        req: GetEdgeAtValidTimeRequest,
    ) -> ToolResult<CallToolResult> {
        let edge_id = self.edge_id_arg(req.edge_id)?;
        let valid_time = self.timestamp_arg(&req.valid_time)?;
        let edge = self
            .db
            .get_edge_at_valid_time(edge_id, valid_time)
            .map_err(|e| {
                self.at_time_error(
                    e,
                    AtTimeTarget::Edge(edge_id),
                    &crate::core::namespace::NamespaceScope::All,
                    RequestedTime {
                        valid_time: &req.valid_time,
                        transaction_time: "now",
                    },
                )
            })?;
        self.success_page(
            json!({
                "valid_time": req.valid_time
            }),
            "edge",
            &self.edge_to_response(&edge, true, time::now()),
        )
    }

    fn handle_get_edge_at_transaction_time(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_get_edge_at_transaction_time(req))
            .into_call_result()
    }

    fn run_get_edge_at_transaction_time(
        &self,
        req: GetEdgeAtTransactionTimeRequest,
    ) -> ToolResult<CallToolResult> {
        let edge_id = self.edge_id_arg(req.edge_id)?;
        let tx_time = self.timestamp_arg(&req.transaction_time)?;
        let edge = self
            .db
            .get_edge_at_transaction_time(edge_id, tx_time)
            .map_err(|e| {
                self.at_time_error(
                    e,
                    AtTimeTarget::Edge(edge_id),
                    &crate::core::namespace::NamespaceScope::All,
                    RequestedTime {
                        valid_time: "now",
                        transaction_time: &req.transaction_time,
                    },
                )
            })?;
        self.success_page(
            json!({
                "transaction_time": req.transaction_time
            }),
            "edge",
            &self.edge_to_response(&edge, true, time::now()),
        )
    }

    fn handle_get_edge_history(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_get_edge_history(req))
            .into_call_result()
    }

    fn run_get_edge_history(&self, req: GetEdgeHistoryRequest) -> ToolResult<CallToolResult> {
        let edge_id = self.edge_id_arg(req.edge_id)?;
        let history = self
            .db
            .get_edge_history(edge_id)
            .map_err(|e| self.db_error(e))?;
        let versions: Vec<_> = history
            .versions
            .iter()
            .map(|v| self.version_row(v))
            .collect();
        self.success_page(
            Self::history_fields("edge_id", req.edge_id, &history.versions),
            "versions",
            &versions,
        )
    }

    fn handle_diff_edge_versions(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_diff_edge_versions(req))
            .into_call_result()
    }

    fn run_diff_edge_versions(&self, req: DiffEdgeVersionsRequest) -> ToolResult<CallToolResult> {
        let edge_id = self.edge_id_arg(req.edge_id)?;
        let from_version = self.version_id_arg(req.from_version)?;
        let to_version = self.version_id_arg(req.to_version)?;
        let diff = self
            .db
            .diff_edge_versions(edge_id, from_version, to_version)
            .map_err(|e| {
                let hint = self.db.get_edge_history(edge_id).ok().and_then(|history| {
                    version_id_hint::unknown_version(
                        EntityKind::Edge,
                        edge_id.as_u64(),
                        &history,
                        from_version,
                        to_version,
                    )
                });
                hint.map_or_else(|| self.db_error(e), |hint| self.error_result(hint))
            })?;
        Ok(self.success_json(self.version_diff_to_response(&diff)))
    }

    // Helper methods for converting internal types to response types

    /// The fields of a history response beside its `versions`. A namespace
    /// other than `default` is shown once, because it never changes.
    fn history_fields(
        id_key: &str,
        id: u64,
        versions: &[crate::query::VersionInfo],
    ) -> serde_json::Value {
        let mut fields = json!({ id_key: id, "version_count": versions.len() });
        let namespace = versions
            .iter()
            .find_map(|v| Self::namespace_field(namespace_of(&v.properties)));
        if let Some(namespace) = namespace {
            fields["namespace"] = json!(namespace);
        }
        fields
    }

    fn version_row<'a>(&self, info: &'a crate::query::VersionInfo) -> VersionRow<'a> {
        VersionRow::new(info, self.property_map_to_json(&info.properties, true))
    }

    fn version_diff_to_response(&self, diff: &crate::query::VersionDiff) -> serde_json::Value {
        let added = self.property_map_to_json(&diff.added, true);
        let removed = self.property_map_to_json(&diff.removed, true);

        let modified: Vec<_> = diff
            .modified
            .iter()
            .map(|(key, old_val, new_val)| {
                let key_str = GLOBAL_INTERNER
                    .resolve_with(*key, |s| s.to_string())
                    .unwrap_or_else(|| format!("{key:?}"));

                json!({
                    "key": key_str,
                    "old_value": self.property_value_to_json(old_val, true),
                    "new_value": self.property_value_to_json(new_val, true)
                })
            })
            .collect();

        json!({
            "from_version": diff.from_version.as_u64(),
            "to_version": diff.to_version.as_u64(),
            "added": added,
            "removed": removed,
            "modified": modified,
            "has_changes": diff.has_changes(),
            "change_count": diff.change_count()
        })
    }

    /// Convert a [`crate::db::GraphSchema`] into its JSON wire representation.
    fn schema_to_json(&self, schema: &crate::db::GraphSchema) -> serde_json::Value {
        let node_labels: Vec<serde_json::Value> = schema
            .node_labels
            .iter()
            .map(|l| {
                json!({
                    "label": l.label,
                    "count": l.count,
                    "property_keys": l.property_keys,
                })
            })
            .collect();

        let edge_types: Vec<serde_json::Value> = schema
            .edge_types
            .iter()
            .map(|e| {
                json!({
                    "edge_type": e.edge_type,
                    "count": e.count,
                    "property_keys": e.property_keys,
                })
            })
            .collect();

        // Per-namespace current node/edge counts (Issue #3349, PR3a): one
        // `{name, node_count, edge_count}` entry per registered-or-populated
        // namespace, sorted by name. Empty for a bi-temporal (`as_of`) schema
        // (the membership index is a current-state acceleration structure).
        // NamespaceCount.name is a user-facing namespace name, never the elided
        // ride-along key.
        let namespaces: Vec<serde_json::Value> = schema
            .namespaces
            .iter()
            .map(|n| {
                json!({
                    "name": n.name,
                    "node_count": n.node_count,
                    "edge_count": n.edge_count,
                })
            })
            .collect();

        json!({
            "node_labels": node_labels,
            "edge_types": edge_types,
            "total_nodes": schema.total_nodes,
            "total_edges": schema.total_edges,
            "sampled": schema.sampled,
            "namespaces": namespaces,
            "as_of": schema.as_of.map(|instant| json!({
                "valid_time": time::to_iso8601(instant.valid_time),
                "transaction_time": time::to_iso8601(instant.transaction_time),
            })),
        })
    }

    /// Discover the graph's schema (labels, edge types, property keys),
    /// optionally as of a bi-temporal instant. Never errors on an empty
    /// database — returns a well-formed, empty summary instead.
    fn handle_get_schema(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_get_schema(req))
            .into_call_result()
    }

    fn run_get_schema(&self, req: GetSchemaRequest) -> ToolResult<CallToolResult> {
        let temporal =
            self.resolve_bitemporal_as_of(&req.as_of_valid_time, &req.as_of_transaction_time)?;
        let schema = match temporal {
            None => self.db.schema(),
            Some((vt, tt)) => self.db.schema_as_of(vt, tt),
        }
        .map_err(|e| self.db_error(e))?;
        Ok(self.success_json(self.schema_to_json(&schema)))
    }

    /// Render a finite timestamp as an RFC3339 string (UTC, microsecond
    /// precision). Falls back to a raw microsecond form for coordinates
    /// outside chrono's representable range rather than panicking.
    fn timestamp_to_rfc3339(ts: Timestamp) -> String {
        let micros = ts.wallclock();
        DateTime::<Utc>::from_timestamp_micros(micros)
            .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Micros, true))
            .unwrap_or_else(|| format!("{micros}us"))
    }

    /// Serialize one dimension's bounds; `None` bounds become explicit JSON
    /// `null`s (never `0`/epoch), so an empty database is unambiguous.
    fn time_bounds_to_json(bounds: &crate::db::TimeBounds) -> serde_json::Value {
        json!({
            "earliest": bounds.earliest.map(Self::timestamp_to_rfc3339),
            "latest": bounds.latest.map(Self::timestamp_to_rfc3339),
        })
    }

    /// Convert a [`crate::db::TemporalExtent`] into its JSON wire
    /// representation. Serialization only — all bounds are computed by
    /// [`AletheiaDB::temporal_extent`]/[`AletheiaDB::temporal_extent_by_label`].
    fn temporal_extent_to_json(extent: &crate::db::TemporalExtent) -> serde_json::Value {
        let mut value = json!({
            "valid_time": Self::time_bounds_to_json(&extent.valid_time),
            "transaction_time": Self::time_bounds_to_json(&extent.transaction_time),
        });

        let label_extents_to_json = |extents: &[crate::db::LabelExtent], key: &str| {
            extents
                .iter()
                .map(|e| {
                    json!({
                        key: e.label,
                        "valid_time": Self::time_bounds_to_json(&e.valid_time),
                        "transaction_time": Self::time_bounds_to_json(&e.transaction_time),
                    })
                })
                .collect::<Vec<_>>()
        };

        if let Some(obj) = value.as_object_mut() {
            if let Some(node_labels) = &extent.node_labels {
                obj.insert(
                    "node_labels".to_string(),
                    serde_json::Value::Array(label_extents_to_json(node_labels, "label")),
                );
            }
            if let Some(edge_types) = &extent.edge_types {
                obj.insert(
                    "edge_types".to_string(),
                    serde_json::Value::Array(label_extents_to_json(edge_types, "edge_type")),
                );
            }
        }

        value
    }

    /// Report the dataset's queryable bi-temporal extent (Issue #3238).
    ///
    /// The handler only serializes: bounds come from the public
    /// `AletheiaDB::temporal_extent` / `temporal_extent_by_label` API.
    fn handle_temporal_extent(&self, args: serde_json::Value) -> CallToolResult {
        // The tool has no required arguments: a call with no `arguments`
        // object at all must behave like `{}`.
        let args = if args.is_null() {
            serde_json::Value::Object(serde_json::Map::new())
        } else {
            args
        };
        self.parse_args(args)
            .and_then(|req| self.run_temporal_extent(req))
            .into_call_result()
    }

    fn run_temporal_extent(&self, req: TemporalExtentRequest) -> ToolResult<CallToolResult> {
        let extent = if req.by_label.unwrap_or(false) {
            self.db.temporal_extent_by_label()
        } else {
            self.db.temporal_extent()
        }
        .map_err(|e| self.db_error(e))?;
        Ok(self.success_json(Self::temporal_extent_to_json(&extent)))
    }

    /// Convert a core [`EntityId`](crate::core::id::EntityId) into the
    /// `(entity_kind, id)` pair used in lineage JSON responses.
    fn lineage_entity_parts(entity: crate::core::id::EntityId) -> (&'static str, u64) {
        match entity {
            crate::core::id::EntityId::Node(id) => ("node", id.as_u64()),
            crate::core::id::EntityId::Edge(id) => ("edge", id.as_u64()),
        }
    }

    /// Serialize one resolved lineage entry (version-pinned ref + depth +
    /// current-state status) for a lineage query response (Issue #3371).
    fn lineage_entry_to_json(entry: &crate::db::LineageViewEntry) -> serde_json::Value {
        let (entity_kind, id) = Self::lineage_entity_parts(entry.reference.entity);
        json!({
            "entity_kind": entity_kind,
            "id": id,
            "version": entry.reference.version.as_u64(),
            "depth": entry.depth,
            "status": entry.status.as_str(),
        })
    }

    /// Shared implementation of the `lineage_upstream` / `lineage_downstream`
    /// tools (Issue #3371): resolve the root, run the closure in `direction`,
    /// paginate, and shape the response with `has_more`/`next_offset` (#3226).
    fn handle_lineage_query(&self, args: serde_json::Value, upstream: bool) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_lineage_query(req, upstream))
            .into_call_result()
    }

    fn run_lineage_query(
        &self,
        req: crate::mcp::tools::LineageQueryRequest,
        upstream: bool,
    ) -> ToolResult<CallToolResult> {
        let root = self.parse_lineage_ref(&crate::mcp::tools::LineageRefRequest {
            entity_kind: req.entity_kind,
            id: req.id,
            version: req.version,
        })?;
        let as_of =
            self.parse_opt_timestamp("as_of_transaction_time", &req.as_of_transaction_time)?;

        // The same caps as every other paginated read tool: the store walks
        // `offset + limit` entries before the page is cut, so both bound the
        // work and the response.
        let page_limit = req.limit.unwrap_or(100).min(MAX_RESULT_LIMIT);
        let offset = req.offset.unwrap_or(0).min(MAX_PAGINATION_OFFSET);
        // Fetch enough to cover the requested page window; slicing happens
        // below so `offset` paginates a stable breadth-first ordering.
        let fetch_limit = offset.saturating_add(page_limit);

        let mut options = crate::core::lineage::LineageQueryOptions::new().with_limit(fetch_limit);
        if let Some(max_depth) = req.max_depth {
            options = options.with_max_depth(max_depth);
        }
        if let Some(as_of) = as_of {
            options = options.with_as_of(as_of);
        }

        let view = if upstream {
            self.db.upstream_lineage(root, options)
        } else {
            self.db.downstream_lineage(root, options)
        };

        let page: Vec<serde_json::Value> = view
            .entries
            .iter()
            .skip(offset)
            .take(page_limit)
            .map(Self::lineage_entry_to_json)
            .collect();
        // The store already bounded the fetch to `fetch_limit`; anything it
        // dropped (limit or depth cap) is reported via `has_more`.
        let has_more = view.has_more;
        let returned = page.len();

        let (root_kind, root_id) = Self::lineage_entity_parts(root.entity);
        let mut response = json!({
            "direction": if upstream { "upstream" } else { "downstream" },
            "root": {
                "entity_kind": root_kind,
                "id": root_id,
                "version": root.version.as_u64(),
            },
            "entries": page,
            "count": returned,
        });
        if let Some(obj) = response.as_object_mut() {
            obj.insert("has_more".to_string(), json!(has_more));
            if has_more {
                obj.insert(
                    "next_offset".to_string(),
                    json!(offset.saturating_add(returned)),
                );
            }
        }
        Ok(self.success_json(response))
    }

    /// Handle the `lineage_upstream` tool (Issue #3371): "what was this fact
    /// derived from?" — the transitive evidence chain.
    fn handle_lineage_upstream(&self, args: serde_json::Value) -> CallToolResult {
        self.handle_lineage_query(args, true)
    }

    /// Handle the `lineage_downstream` tool (Issue #3371): "what has been
    /// derived from this fact?" — the retraction blast-radius report.
    fn handle_lineage_downstream(&self, args: serde_json::Value) -> CallToolResult {
        self.handle_lineage_query(args, false)
    }

    // ========================================================================
    // Belief-revision audit (Issue #3362)
    //
    // Advertised unconditionally (Design A). The real handler body lives under
    // `#[cfg(feature = "semantic-temporal")]`; a `#[cfg(not(...))]` twin returns
    // a structured `FAILED_PRECONDITION` (mirroring `semantic_search_unavailable`)
    // so a caller on a build without the feature gets an actionable error rather
    // than an "unknown tool".
    // ========================================================================

    /// Structured `FAILED_PRECONDITION` returned by `get_belief_revisions` when
    /// the `semantic-temporal` feature is not compiled into this build.
    #[cfg(not(feature = "semantic-temporal"))]
    fn handle_get_belief_revisions(&self, _args: serde_json::Value) -> CallToolResult {
        self.error_result(
            McpError::new(
                McpErrorCode::FailedPrecondition,
                "Tool 'get_belief_revisions' requires the `semantic-temporal` feature, which is \
                 not compiled into this build. Rebuild AletheiaDB with `--features \
                 semantic-temporal` to enable it."
                    .to_string(),
            )
            .details(json!({
                "tool": "get_belief_revisions",
                "required_feature": "semantic-temporal",
            })),
        )
        .into()
    }

    /// Handle the `get_belief_revisions` tool (Issue #3362): classify an
    /// entity's stored belief revisions and return the §9 JSON shape.
    #[cfg(feature = "semantic-temporal")]
    fn handle_get_belief_revisions(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_get_belief_revisions(req))
            .into_call_result()
    }

    #[cfg(feature = "semantic-temporal")]
    fn run_get_belief_revisions(
        &self,
        req: GetBeliefRevisionsRequest,
    ) -> ToolResult<CallToolResult> {
        use crate::core::id::EntityId;
        use crate::experimental::temporal::belief_revision::RevisionOptions;

        // Resolve the entity id (an out-of-range id is a caller fault →
        // INVALID_ARGUMENT with the bare id-validation message).
        let entity = match req.entity_kind.as_str() {
            "node" => EntityId::Node(self.node_id_arg(req.id)?),
            "edge" => EntityId::Edge(self.edge_id_arg(req.id)?),
            other => {
                return Err(self.invalid_argument(&format!(
                    "entity_kind must be 'node' or 'edge', got '{other}'"
                )));
            }
        };

        let mut options = RevisionOptions::new();
        if let Some(ref key) = req.property_key {
            options = options.with_property_key(key.clone());
        }
        if let Some(ref ts_str) = req.as_of_transaction_time {
            options = options.with_as_of_transaction_time(self.timestamp_arg(ts_str)?);
        }
        if let Some(limit) = req.limit {
            options = options.with_limit(limit);
        }

        let log = self
            .db
            .belief_revisions(entity, &options)
            .map_err(|e| self.db_error(e))?;
        Ok(self.success_json(self.belief_revision_log_to_json(&log)))
    }

    /// Serialize a [`BeliefRevisionLog`] into the Issue #3362 §9 JSON shape.
    #[cfg(feature = "semantic-temporal")]
    fn belief_revision_log_to_json(
        &self,
        log: &crate::experimental::temporal::belief_revision::BeliefRevisionLog,
    ) -> serde_json::Value {
        use crate::core::id::EntityId;

        let (kind, id) = match log.entity {
            EntityId::Node(nid) => ("node", nid.as_u64()),
            EntityId::Edge(eid) => ("edge", eid.as_u64()),
        };

        let revisions: Vec<serde_json::Value> = log
            .revisions
            .iter()
            .map(|r| self.revision_to_json(r))
            .collect();

        let confidence_trajectory: Vec<serde_json::Value> = log
            .revisions
            .iter()
            .map(|r| match r.confidence {
                Some(c) => json!(c),
                None => serde_json::Value::Null,
            })
            .collect();

        json!({
            "entity": { "kind": kind, "id": id },
            "property_key": log.property_key,
            "as_of_transaction_time": log
                .as_of_transaction_time
                .map(Self::format_timestamp_rfc3339),
            "revisions": revisions,
            "confidence_trajectory": confidence_trajectory,
            "has_more": log.has_more,
        })
    }

    /// Serialize a single [`Revision`] entry (Issue #3362 §9).
    #[cfg(feature = "semantic-temporal")]
    fn revision_to_json(
        &self,
        rev: &crate::experimental::temporal::belief_revision::Revision,
    ) -> serde_json::Value {
        let changes: Vec<serde_json::Value> = rev
            .changes
            .iter()
            .map(|c| {
                json!({
                    "key": c.key,
                    "prior": c.prior.as_ref().map(Self::property_value_to_exported_json),
                    "new": c.new.as_ref().map(Self::property_value_to_exported_json),
                })
            })
            .collect();

        let provenance = rev.provenance.as_ref().map(|p| {
            json!({
                "source": p.source(),
                "confidence": p.confidence(),
                "note": p.note(),
                "correlation_id": p.correlation_id(),
                "principal": p.principal(),
            })
        });

        json!({
            "version_number": rev.version_number,
            "version_id": rev.version_id.as_u64(),
            "transaction_time": Self::format_timestamp_rfc3339(rev.transaction_time),
            "valid_from": Self::format_timestamp_rfc3339(rev.valid_from),
            "valid_to": rev.valid_to.map(Self::format_timestamp_rfc3339),
            "classification": rev.class.as_str(),
            "changes": changes,
            "provenance": provenance,
            "confidence": rev.confidence,
        })
    }

    /// Serialize a [`PropertyValue`] into the self-describing tagged shape used
    /// by belief-revision `changes` (mirrors `audit::model::ExportedValue`:
    /// `{"type": "...", "value": ...}`), independent of the `audit-export`
    /// feature so it is available under a bare `semantic-temporal` build.
    #[cfg(feature = "semantic-temporal")]
    fn property_value_to_exported_json(value: &PropertyValue) -> serde_json::Value {
        match value {
            PropertyValue::Null => json!({ "type": "null" }),
            PropertyValue::Bool(b) => json!({ "type": "bool", "value": b }),
            PropertyValue::Int(i) => json!({ "type": "int", "value": i }),
            PropertyValue::Float(f) => json!({ "type": "float", "value": f.to_string() }),
            PropertyValue::String(s) => json!({ "type": "string", "value": s.to_string() }),
            PropertyValue::Bytes(b) => {
                json!({ "type": "bytes", "hex": crate::core::hex::encode(b) })
            }
            PropertyValue::Array(values) => json!({
                "type": "array",
                "values": values
                    .iter()
                    .map(Self::property_value_to_exported_json)
                    .collect::<Vec<_>>(),
            }),
            PropertyValue::Vector(v) => json!({
                "type": "vector",
                "values": v.iter().map(|f| f64::from(*f).to_string()).collect::<Vec<_>>(),
            }),
            PropertyValue::SparseVector(sv) => json!({
                "type": "sparse_vector",
                "dimension": sv.dimension(),
                "indices": sv.indices().to_vec(),
                "values": sv.values().iter().map(std::string::ToString::to_string).collect::<Vec<_>>(),
            }),
        }
    }

    // ========================================================================
    // Temporal drift-alarm management (Issue #3367 / PR #3728).
    //
    // Advertised unconditionally (Design A). Real handlers gate on
    // `semantic-temporal`; a `#[cfg(not(...))]` twin returns a structured
    // FAILED_PRECONDITION with `{tool, required_feature}`.
    // ========================================================================

    /// Structured FAILED_PRECONDITION for a `semantic-temporal`-gated tool when
    /// the feature is not compiled into this build.
    #[cfg(not(feature = "semantic-temporal"))]
    fn semantic_temporal_unavailable(&self, tool: &str) -> CallToolResult {
        self.error_result(
            McpError::new(
                McpErrorCode::FailedPrecondition,
                format!(
                    "Tool '{tool}' requires the `semantic-temporal` feature, which is not \
                     compiled into this build. Rebuild AletheiaDB with `--features \
                     semantic-temporal` to enable it."
                ),
            )
            .details(json!({ "tool": tool, "required_feature": "semantic-temporal" })),
        )
        .into()
    }

    #[cfg(not(feature = "semantic-temporal"))]
    fn handle_create_drift_monitor(&self, _args: serde_json::Value) -> CallToolResult {
        self.semantic_temporal_unavailable("create_drift_monitor")
    }

    #[cfg(not(feature = "semantic-temporal"))]
    fn handle_list_drift_monitors(&self, _args: serde_json::Value) -> CallToolResult {
        self.semantic_temporal_unavailable("list_drift_monitors")
    }

    #[cfg(not(feature = "semantic-temporal"))]
    fn handle_delete_drift_monitor(&self, _args: serde_json::Value) -> CallToolResult {
        self.semantic_temporal_unavailable("delete_drift_monitor")
    }

    #[cfg(not(feature = "semantic-temporal"))]
    fn handle_query_drift_alarms(&self, _args: serde_json::Value) -> CallToolResult {
        self.semantic_temporal_unavailable("query_drift_alarms")
    }

    #[cfg(not(feature = "semantic-temporal"))]
    fn handle_resolve_drift_alarm(&self, _args: serde_json::Value) -> CallToolResult {
        self.semantic_temporal_unavailable("resolve_drift_alarm")
    }

    #[cfg(not(feature = "semantic-temporal"))]
    fn handle_contradiction_genealogy(&self, _args: serde_json::Value) -> CallToolResult {
        self.semantic_temporal_unavailable("contradiction_genealogy")
    }

    #[cfg(not(feature = "semantic-temporal"))]
    fn handle_find_contradictions(&self, _args: serde_json::Value) -> CallToolResult {
        self.semantic_temporal_unavailable("find_contradictions")
    }

    #[cfg(not(feature = "semantic-temporal"))]
    fn handle_counterfactual_replay(&self, _args: serde_json::Value) -> CallToolResult {
        self.semantic_temporal_unavailable("counterfactual_replay")
    }

    /// Parse a `cosine` / `euclidean` / `angular` metric token.
    #[cfg(feature = "semantic-temporal")]
    fn parse_drift_metric(
        &self,
        s: &str,
    ) -> std::result::Result<crate::index::vector::temporal::DriftMetric, String> {
        use crate::index::vector::temporal::DriftMetric;
        match s.trim().to_ascii_lowercase().as_str() {
            "cosine" => Ok(DriftMetric::Cosine),
            "euclidean" => Ok(DriftMetric::Euclidean),
            "angular" => Ok(DriftMetric::Angular),
            other => Err(format!(
                "metric must be 'cosine', 'euclidean', or 'angular', got '{other}'"
            )),
        }
    }

    /// Lowercase token for a drift metric.
    #[cfg(feature = "semantic-temporal")]
    fn drift_metric_str(m: crate::index::vector::temporal::DriftMetric) -> &'static str {
        use crate::index::vector::temporal::DriftMetric;
        match m {
            DriftMetric::Cosine => "cosine",
            DriftMetric::Euclidean => "euclidean",
            DriftMetric::Angular => "angular",
        }
    }

    /// Serialize a [`DriftMonitor`] to its documented JSON shape.
    #[cfg(feature = "semantic-temporal")]
    fn drift_monitor_to_json(
        &self,
        m: &crate::experimental::temporal::drift_alarm::DriftMonitor,
    ) -> serde_json::Value {
        use crate::experimental::temporal::drift_alarm::EvalMode;
        let spec = &m.spec;
        let (mode, interval): (&str, serde_json::Value) = match spec.mode {
            EvalMode::OnWrite => ("on_write", serde_json::Value::Null),
            EvalMode::Scheduled { interval } => (
                "scheduled",
                json!(u64::try_from(interval.as_micros()).unwrap_or(u64::MAX)),
            ),
        };
        json!({
            "id": m.id.get(),
            "created_at": Self::format_timestamp_rfc3339(m.created_at),
            "spec": {
                "property_key": spec.property_key,
                "label": spec.label,
                "entities": spec
                    .entities
                    .as_ref()
                    .map(|v| v.iter().map(|n| n.as_u64()).collect::<Vec<_>>()),
                "metric": Self::drift_metric_str(spec.metric),
                "threshold": spec.threshold,
                "window_micros": u64::try_from(spec.window.as_micros()).unwrap_or(u64::MAX),
                "target": spec.target.as_str(),
                "mode": mode,
                "scheduled_interval_micros": interval,
            },
        })
    }

    /// Serialize a [`DriftAlarm`] to its documented JSON shape.
    #[cfg(feature = "semantic-temporal")]
    fn drift_alarm_to_json(
        &self,
        a: &crate::experimental::temporal::drift_alarm::DriftAlarm,
    ) -> serde_json::Value {
        json!({
            "alarm_id": a.alarm_id.as_u64(),
            "monitor_id": a.monitor_id.get(),
            "entity": a.entity.map(|n| n.as_u64()),
            "label": a.label,
            "measured_distance": a.measured_distance,
            "threshold": a.threshold,
            "metric": Self::drift_metric_str(a.metric),
            "compared_now": Self::format_timestamp_rfc3339(a.compared_now),
            "compared_past": Self::format_timestamp_rfc3339(a.compared_past),
            "from_version": a.from_version.map(|v| v.as_u64()),
            "to_version": a.to_version.map(|v| v.as_u64()),
            "resolved": a.resolved,
            "fired_at": Self::format_timestamp_rfc3339(a.fired_at),
        })
    }

    /// Handle `create_drift_monitor` (Write, Issue #3367).
    #[cfg(feature = "semantic-temporal")]
    fn handle_create_drift_monitor(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_create_drift_monitor(req))
            .into_call_result()
    }

    #[cfg(feature = "semantic-temporal")]
    fn run_create_drift_monitor(
        &self,
        req: CreateDriftMonitorRequest,
    ) -> ToolResult<CallToolResult> {
        use crate::experimental::temporal::drift_alarm::{DriftMonitorSpec, DriftTarget, EvalMode};

        let metric = self
            .parse_drift_metric(&req.metric)
            .map_err(|msg| self.invalid_argument(&msg))?;
        let target = match req.target.as_str() {
            "per_entity" => DriftTarget::PerEntity,
            "label_centroid" => DriftTarget::LabelCentroid,
            other => {
                return Err(self.invalid_argument(&format!(
                    "target must be 'per_entity' or 'label_centroid', got '{other}'"
                )));
            }
        };
        let mode = match (req.mode.as_str(), req.scheduled_interval_micros) {
            ("on_write", _) => EvalMode::OnWrite,
            ("scheduled", Some(us)) => EvalMode::Scheduled {
                interval: std::time::Duration::from_micros(us),
            },
            ("scheduled", None) => {
                return Err(
                    self.invalid_argument("mode 'scheduled' requires scheduled_interval_micros")
                );
            }
            (other, _) => {
                return Err(self.invalid_argument(&format!(
                    "mode must be 'on_write' or 'scheduled', got '{other}'"
                )));
            }
        };
        let entities = req
            .entities
            .map(|ids| {
                ids.into_iter()
                    .map(|raw| self.node_id_arg(raw))
                    .collect::<ToolResult<Vec<_>>>()
            })
            .transpose()?;

        let spec = DriftMonitorSpec {
            property_key: req.property_key,
            label: req.label,
            entities,
            metric,
            threshold: req.threshold,
            window: std::time::Duration::from_micros(req.window_micros),
            target,
            mode,
        };

        let monitor = self
            .db
            .create_drift_monitor(spec)
            .map_err(|e| self.db_error(e))?;
        Ok(self.success_json(self.drift_monitor_to_json(&monitor)))
    }

    /// Handle `list_drift_monitors` (Read, Issue #3367).
    #[cfg(feature = "semantic-temporal")]
    fn handle_list_drift_monitors(&self, args: serde_json::Value) -> CallToolResult {
        match self.parse_args::<ListDriftMonitorsRequest>(args) {
            Ok(_) => self.run_list_drift_monitors(),
            Err(e) => e.into(),
        }
    }

    #[cfg(feature = "semantic-temporal")]
    fn run_list_drift_monitors(&self) -> CallToolResult {
        let monitors = self.db.list_drift_monitors();
        let list: Vec<serde_json::Value> = monitors
            .iter()
            .map(|m| self.drift_monitor_to_json(m))
            .collect();
        self.success_json(json!({ "monitors": list, "count": monitors.len() }))
    }

    /// Handle `delete_drift_monitor` (Write, Issue #3367).
    #[cfg(feature = "semantic-temporal")]
    fn handle_delete_drift_monitor(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_delete_drift_monitor(req))
            .into_call_result()
    }

    #[cfg(feature = "semantic-temporal")]
    fn run_delete_drift_monitor(
        &self,
        req: DeleteDriftMonitorRequest,
    ) -> ToolResult<CallToolResult> {
        use crate::experimental::temporal::drift_alarm::MonitorId;
        self.db
            .delete_drift_monitor(MonitorId::new(req.id))
            .map_err(|e| self.db_error(e))?;
        Ok(self.success_json(json!({ "deleted": true, "id": req.id })))
    }

    /// Handle `query_drift_alarms` (Read, Issue #3367).
    #[cfg(feature = "semantic-temporal")]
    fn handle_query_drift_alarms(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_query_drift_alarms(req))
            .into_call_result()
    }

    #[cfg(feature = "semantic-temporal")]
    fn run_query_drift_alarms(&self, req: QueryDriftAlarmsRequest) -> ToolResult<CallToolResult> {
        use crate::experimental::temporal::drift_alarm::{
            DEFAULT_ALARM_QUERY_LIMIT, DriftAlarmFilter, MonitorId,
        };

        let time_range = self.timestamp_window(
            &req.time_range_start,
            &req.time_range_end,
            "time_range_start",
            "time_range_end",
        )?;
        let filter = DriftAlarmFilter {
            monitor_id: req.monitor_id.map(MonitorId::new),
            label: req.label,
            resolved: req.resolved,
            time_range,
            limit: req.limit.unwrap_or(DEFAULT_ALARM_QUERY_LIMIT),
        };

        let alarms = self
            .db
            .query_drift_alarms(&filter)
            .map_err(|e| self.db_error(e))?;
        let list: Vec<serde_json::Value> =
            alarms.iter().map(|a| self.drift_alarm_to_json(a)).collect();
        Ok(self.success_json(json!({ "alarms": list, "count": alarms.len() })))
    }

    /// A `[start, end)` timestamp window from two optional bounds that must
    /// be given together. A bad timestamp is INVALID_ARGUMENT with the bare
    /// parse message.
    #[cfg(feature = "semantic-temporal")]
    fn timestamp_window(
        &self,
        start: &Option<String>,
        end: &Option<String>,
        start_name: &str,
        end_name: &str,
    ) -> ToolResult<Option<(Timestamp, Timestamp)>> {
        match (start, end) {
            (Some(s), Some(e)) => Ok(Some((self.timestamp_arg(s)?, self.timestamp_arg(e)?))),
            (None, None) => Ok(None),
            _ => Err(self.invalid_argument(&format!(
                "{start_name} and {end_name} must be provided together"
            ))),
        }
    }

    /// Handle `resolve_drift_alarm` (Write, Issue #3367).
    #[cfg(feature = "semantic-temporal")]
    fn handle_resolve_drift_alarm(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_resolve_drift_alarm(req))
            .into_call_result()
    }

    #[cfg(feature = "semantic-temporal")]
    fn run_resolve_drift_alarm(&self, req: ResolveDriftAlarmRequest) -> ToolResult<CallToolResult> {
        let alarm_id = self.node_id_arg(req.alarm_id)?;
        let alarm = self
            .db
            .resolve_drift_alarm(alarm_id)
            .map_err(|e| self.db_error(e))?;
        Ok(self.success_json(self.drift_alarm_to_json(&alarm)))
    }

    // ========================================================================
    // Contradiction genealogy (Issue #3352 / PR #3742).
    // ========================================================================

    /// Serialize a [`ClaimRef`] to `{entity_kind, id, version}`.
    #[cfg(feature = "semantic-temporal")]
    fn claim_ref_to_json(
        r: &crate::experimental::temporal::contradiction_genealogy::ClaimRef,
    ) -> serde_json::Value {
        let (kind, id) = Self::lineage_entity_parts(r.entity);
        json!({ "entity_kind": kind, "id": id, "version": r.version.as_u64() })
    }

    /// Serialize a bi-temporal coordinate.
    #[cfg(feature = "semantic-temporal")]
    fn bitemporal_coord_to_json(
        c: crate::experimental::temporal::contradiction_genealogy::BiTemporalCoordinate,
    ) -> serde_json::Value {
        json!({
            "transaction_time": Self::format_timestamp_rfc3339(c.transaction_time),
            "valid_time": Self::format_timestamp_rfc3339(c.valid_time),
        })
    }

    /// Serialize a competing claim.
    #[cfg(feature = "semantic-temporal")]
    fn competing_claim_to_json(
        &self,
        c: &crate::experimental::temporal::contradiction_genealogy::CompetingClaim,
    ) -> serde_json::Value {
        json!({
            "claim": Self::claim_ref_to_json(&c.claim),
            "value_display": c.value_display,
            "valid_from": Self::format_timestamp_rfc3339(c.valid_from),
            "valid_to": c.valid_to.map(Self::format_timestamp_rfc3339),
            "transaction_from": Self::format_timestamp_rfc3339(c.transaction_from),
            "transaction_to": c.transaction_to.map(Self::format_timestamp_rfc3339),
            "is_current": c.is_current,
            "provenance": c.provenance.as_ref().map(|p| json!({
                "source": p.source,
                "confidence": p.confidence,
                "note": p.note,
            })),
            "origin": c.origin.as_str(),
            "supersedes": c.supersedes.map(|v| v.as_u64()),
            "superseded_by": c.superseded_by.map(|v| v.as_u64()),
        })
    }

    /// Serialize a divergence pair.
    #[cfg(feature = "semantic-temporal")]
    fn divergence_pair_to_json(
        p: &crate::experimental::temporal::contradiction_genealogy::DivergencePair,
    ) -> serde_json::Value {
        json!({
            "earlier": Self::claim_ref_to_json(&p.earlier),
            "later": Self::claim_ref_to_json(&p.later),
            "kind": p.kind.as_str(),
            "coordinate": Self::bitemporal_coord_to_json(p.coordinate),
            "overlapping_valid_from": Self::format_timestamp_rfc3339(p.overlapping_valid_from),
            "overlapping_valid_to": p.overlapping_valid_to.map(Self::format_timestamp_rfc3339),
        })
    }

    /// Serialize a per-source summary.
    #[cfg(feature = "semantic-temporal")]
    fn source_summary_to_json(
        s: &crate::experimental::temporal::contradiction_genealogy::SourceSummary,
    ) -> serde_json::Value {
        json!({
            "source": s.source,
            "backs_values": s.backs_values,
            "claim_count": s.claim_count,
            "min_confidence": s.min_confidence,
            "max_confidence": s.max_confidence,
            "latest_confidence": s.latest_confidence,
            "most_recent_assertion": Self::format_timestamp_rfc3339(s.most_recent_assertion),
        })
    }

    /// Serialize a full [`ContradictionGenealogy`].
    #[cfg(feature = "semantic-temporal")]
    fn contradiction_genealogy_to_json(
        &self,
        g: &crate::experimental::temporal::contradiction_genealogy::ContradictionGenealogy,
    ) -> serde_json::Value {
        json!({
            "entity": g.entity.map(|e| {
                let (kind, id) = Self::lineage_entity_parts(e);
                json!({ "entity_kind": kind, "id": id })
            }),
            "property": g.property,
            "claims": g
                .claims
                .iter()
                .map(|c| self.competing_claim_to_json(c))
                .collect::<Vec<_>>(),
            "pairs": g.pairs.iter().map(Self::divergence_pair_to_json).collect::<Vec<_>>(),
            "divergence_point": g.divergence_point.map(Self::bitemporal_coord_to_json),
            "sources": g.sources.iter().map(Self::source_summary_to_json).collect::<Vec<_>>(),
            "narrative": g.narrative,
            "truncated": g.truncated,
        })
    }

    /// Serialize a [`ContradictionScan`].
    #[cfg(feature = "semantic-temporal")]
    fn contradiction_scan_to_json(
        &self,
        scan: &crate::experimental::temporal::contradiction_genealogy::ContradictionScan,
    ) -> serde_json::Value {
        let contradictions: Vec<serde_json::Value> = scan
            .contradictions
            .iter()
            .map(|s| {
                let (kind, id) = Self::lineage_entity_parts(s.entity);
                json!({
                    "entity": { "entity_kind": kind, "id": id },
                    "property": s.property,
                    "claim_count": s.claim_count,
                    "divergence_point": Self::bitemporal_coord_to_json(s.divergence_point),
                    "classification": s.classification.as_str(),
                })
            })
            .collect();
        json!({
            "contradictions": contradictions,
            "scanned_entities": scan.scanned_entities,
            "sampled": scan.sampled,
            "has_more": scan.has_more,
            "next_offset": scan.next_offset,
        })
    }

    /// Parse an `entity_kind` + id into an [`EntityId`], refusing a bad kind
    /// or an out-of-range id with `INVALID_ARGUMENT`.
    #[cfg(any(feature = "semantic-temporal", feature = "semantic-reasoning"))]
    fn parse_entity_kind_ct(&self, kind: &str, id: u64) -> ToolResult<crate::core::id::EntityId> {
        use crate::core::id::EntityId;
        match kind.trim().to_ascii_lowercase().as_str() {
            "node" => NodeId::new(id)
                .map(EntityId::Node)
                .map_err(|e| self.invalid_argument(&e.to_string())),
            "edge" => EdgeId::new(id)
                .map(EntityId::Edge)
                .map_err(|e| self.invalid_argument(&e.to_string())),
            other => Err(self.invalid_argument(&format!(
                "entity_kind must be 'node' or 'edge', got '{other}'"
            ))),
        }
    }

    /// Handle `contradiction_genealogy` (Read, Issue #3352).
    #[cfg(feature = "semantic-temporal")]
    fn handle_contradiction_genealogy(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_contradiction_genealogy(req))
            .into_call_result()
    }

    #[cfg(feature = "semantic-temporal")]
    fn run_contradiction_genealogy(
        &self,
        req: ContradictionGenealogyRequest,
    ) -> ToolResult<CallToolResult> {
        use crate::experimental::temporal::contradiction_genealogy::{
            ClaimRef, ContradictionTarget, GenealogyOptions,
        };

        let target = if let Some(claims) = req.claims {
            let mut refs = Vec::with_capacity(claims.len());
            for c in &claims {
                let entity = self.parse_entity_kind_ct(&c.entity_kind, c.id)?;
                let version =
                    VersionId::new(c.version).map_err(|e| self.invalid_argument(&e.to_string()))?;
                refs.push(ClaimRef { entity, version });
            }
            ContradictionTarget::Claims(refs)
        } else {
            let kind = req.entity_kind.as_deref().ok_or_else(|| {
                self.invalid_argument(
                    "provide either 'claims' or 'entity_kind' + 'id' + 'property'",
                )
            })?;
            let id = req.id.ok_or_else(|| {
                self.invalid_argument("'id' is required when targeting a single entity")
            })?;
            let property = req.property.ok_or_else(|| {
                self.invalid_argument("'property' is required when targeting a single entity")
            })?;
            let entity = self.parse_entity_kind_ct(kind, id)?;
            ContradictionTarget::EntityProperty { entity, property }
        };

        let mut options = GenealogyOptions::new();
        if let Some(ts) = req.as_of_transaction_time {
            options = options.with_as_of_transaction_time(self.timestamp_arg(&ts)?);
        }
        if let Some(m) = req.max_claims {
            options = options.with_max_claims(m);
        }
        if let Some(m) = req.max_sources {
            options = options.with_max_sources(m);
        }

        let genealogy = self
            .db
            .contradiction_genealogy(target, &options)
            .map_err(|e| self.db_error(e))?;
        Ok(self.success_json(self.contradiction_genealogy_to_json(&genealogy)))
    }

    /// Handle `find_contradictions` (Read, Issue #3352).
    #[cfg(feature = "semantic-temporal")]
    fn handle_find_contradictions(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_find_contradictions(req))
            .into_call_result()
    }

    #[cfg(feature = "semantic-temporal")]
    fn run_find_contradictions(
        &self,
        req: FindContradictionsRequest,
    ) -> ToolResult<CallToolResult> {
        use crate::experimental::temporal::contradiction_genealogy::{
            ContradictionScope, DEFAULT_CONTRADICTION_LIMIT, EntityKindScope,
        };

        let entity_kind = match req.entity_kind.trim().to_ascii_lowercase().as_str() {
            "nodes" => EntityKindScope::Nodes,
            "edges" => EntityKindScope::Edges,
            "both" => EntityKindScope::Both,
            other => {
                return Err(self.invalid_argument(&format!(
                    "entity_kind must be 'nodes', 'edges', or 'both', got '{other}'"
                )));
            }
        };

        let valid_time_window = self.timestamp_window(
            &req.valid_time_start,
            &req.valid_time_end,
            "valid_time_start",
            "valid_time_end",
        )?;
        let transaction_time_window = self.timestamp_window(
            &req.transaction_time_start,
            &req.transaction_time_end,
            "transaction_time_start",
            "transaction_time_end",
        )?;

        let scope = ContradictionScope {
            entity_kind,
            label: req.label,
            property: req.property,
            valid_time_window,
            transaction_time_window,
            limit: req.limit.unwrap_or(DEFAULT_CONTRADICTION_LIMIT),
            offset: req.offset.unwrap_or(0),
        };

        let scan = self
            .db
            .find_contradictions(&scope)
            .map_err(|e| self.db_error(e))?;
        Ok(self.success_json(self.contradiction_scan_to_json(&scan)))
    }

    // ========================================================================
    // Counterfactual replay (Issue #3357 / PR #3743).
    // ========================================================================

    /// Serialize a [`DivergenceReport`], stamping the AC8 `counterfactual: true`
    /// per-response marker.
    #[cfg(feature = "semantic-temporal")]
    fn counterfactual_report_to_json(
        &self,
        r: &crate::experimental::temporal::counterfactual::DivergenceReport,
    ) -> serde_json::Value {
        let entity_json = |e: &crate::core::id::EntityId| {
            let (kind, id) = Self::lineage_entity_parts(*e);
            json!({ "entity_kind": kind, "id": id })
        };
        json!({
            "counterfactual": true,
            "excluded_writes": r.excluded_writes(),
            "unattributed_writes_encountered": r.unattributed_writes_encountered(),
            "orphaned_updates": r.orphaned_updates(),
            "entities_changed": r.entities_changed(),
            "entities_removed": r.entities_removed(),
            "changed_entities": r.changed_entities().iter().map(entity_json).collect::<Vec<_>>(),
            "removed_entities": r.removed_entities().iter().map(entity_json).collect::<Vec<_>>(),
        })
    }

    /// Handle `counterfactual_replay` (Read, Issue #3357).
    #[cfg(feature = "semantic-temporal")]
    fn handle_counterfactual_replay(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_counterfactual_replay(req))
            .into_call_result()
    }

    #[cfg(feature = "semantic-temporal")]
    fn run_counterfactual_replay(
        &self,
        req: CounterfactualReplayRequest,
    ) -> ToolResult<CallToolResult> {
        use crate::experimental::temporal::counterfactual::{
            CounterfactualConfig, CounterfactualError, ExclusionPredicate,
        };

        let CounterfactualReplayRequest {
            name,
            exclude_source,
            exclude_sources,
            within_transaction_from,
            within_transaction_to,
            max_replay_versions,
        } = req;

        let mut predicate = match (exclude_source, exclude_sources) {
            (Some(s), None) => ExclusionPredicate::source(s),
            (None, Some(list)) => {
                if list.is_empty() {
                    return Err(self.invalid_argument("exclude_sources must be a non-empty array"));
                }
                ExclusionPredicate::sources(list)
            }
            (None, None) => {
                return Err(self.invalid_argument(
                    "provide exactly one of 'exclude_source' or 'exclude_sources'",
                ));
            }
            (Some(_), Some(_)) => {
                return Err(self.invalid_argument(
                    "provide only one of 'exclude_source' or 'exclude_sources', not both",
                ));
            }
        };

        let from = self.parse_opt_timestamp("within_transaction_from", &within_transaction_from)?;
        let to = self.parse_opt_timestamp("within_transaction_to", &within_transaction_to)?;
        if from.is_some() || to.is_some() {
            predicate = predicate.within_transaction_time(from, to);
        }

        let mut config = CounterfactualConfig::default();
        if let Some(cap) = max_replay_versions {
            config.max_replay_versions = cap;
        }

        match self.db.counterfactual_replay(name, predicate, config) {
            Ok(view) => Ok(self.success_json(self.counterfactual_report_to_json(view.report()))),
            Err(CounterfactualError::HistoryTooLarge { versions, cap }) => Err(self.error_result(
                McpError::new(
                    McpErrorCode::FailedPrecondition,
                    format!(
                        "recorded history too large for counterfactual replay: {versions} \
                         versions exceeds cap of {cap}"
                    ),
                )
                .details(json!({ "versions": versions, "cap": cap })),
            )),
            Err(CounterfactualError::NotFound(m)) => {
                Err(self.error_result(McpError::new(McpErrorCode::NotFound, m)))
            }
            Err(CounterfactualError::Internal(m)) => {
                Err(self.error_result(McpError::new(McpErrorCode::Internal, m)))
            }
        }
    }

    // ========================================================================
    // Trust propagation (Issue #3382 / PR #3748). Gated on `semantic-reasoning`.
    // ========================================================================

    /// Structured FAILED_PRECONDITION for a `semantic-reasoning`-gated tool when
    /// the feature is not compiled into this build.
    #[cfg(not(feature = "semantic-reasoning"))]
    fn semantic_reasoning_unavailable(&self, tool: &str) -> CallToolResult {
        self.error_result(
            McpError::new(
                McpErrorCode::FailedPrecondition,
                format!(
                    "Tool '{tool}' requires the `semantic-reasoning` feature, which is not \
                     compiled into this build. Rebuild AletheiaDB with `--features \
                     semantic-reasoning` to enable it."
                ),
            )
            .details(json!({ "tool": tool, "required_feature": "semantic-reasoning" })),
        )
        .into()
    }

    #[cfg(not(feature = "semantic-reasoning"))]
    fn handle_trust_breakdown(&self, _args: serde_json::Value) -> CallToolResult {
        self.semantic_reasoning_unavailable("trust_breakdown")
    }

    #[cfg(not(feature = "semantic-reasoning"))]
    fn handle_list_trust_policies(&self, _args: serde_json::Value) -> CallToolResult {
        self.semantic_reasoning_unavailable("list_trust_policies")
    }

    /// Serialize a [`TrustBreakdown`] tree recursively.
    #[cfg(feature = "semantic-reasoning")]
    fn trust_breakdown_to_json(
        &self,
        b: &crate::experimental::reasoning::trust_propagation::TrustBreakdown,
    ) -> serde_json::Value {
        let (kind, id) = Self::lineage_entity_parts(b.reference.entity);
        json!({
            "reference": {
                "entity_kind": kind,
                "id": id,
                "version": b.reference.version.as_u64(),
            },
            "status": b.status.as_str(),
            "confidence": b.confidence,
            "source": b.source.as_str(),
            "combinator": b.combinator.map(|c| c.as_str()),
            "truncated": b.truncated,
            "children": b
                .children
                .iter()
                .map(|c| self.trust_breakdown_to_json(c))
                .collect::<Vec<_>>(),
        })
    }

    /// Whether any node in a breakdown tree was truncated.
    #[cfg(feature = "semantic-reasoning")]
    fn trust_breakdown_has_more(
        b: &crate::experimental::reasoning::trust_propagation::TrustBreakdown,
    ) -> bool {
        b.truncated || b.children.iter().any(Self::trust_breakdown_has_more)
    }

    /// Handle `trust_breakdown` (Read, Issue #3382).
    #[cfg(feature = "semantic-reasoning")]
    fn handle_trust_breakdown(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_trust_breakdown(req))
            .into_call_result()
    }

    #[cfg(feature = "semantic-reasoning")]
    fn run_trust_breakdown(&self, req: TrustBreakdownRequest) -> ToolResult<CallToolResult> {
        use crate::core::lineage::LineageRef;
        use crate::experimental::reasoning::trust_propagation::TrustOptions;

        let entity = self.parse_entity_kind_ct(&req.entity_kind, req.id)?;
        let version = self.version_id_arg(req.version)?;
        let root = LineageRef::new(entity, version);

        let mut options = TrustOptions::new();
        if let Some(d) = req.max_depth {
            options = options.with_max_depth(d);
        }
        if let Some(n) = req.limit {
            options = options.with_max_nodes(n);
        }
        if let Some(ts) = req.as_of_transaction_time {
            options = options.with_as_of(self.timestamp_arg(&ts)?);
        }

        let breakdown = self.db.trust_breakdown(root, &options);
        let mut response = self.trust_breakdown_to_json(&breakdown);
        if let Some(obj) = response.as_object_mut() {
            obj.insert(
                "has_more".to_string(),
                json!(Self::trust_breakdown_has_more(&breakdown)),
            );
        }
        Ok(self.success_json(response))
    }

    /// Handle `list_trust_policies` (Read, Issue #3382).
    #[cfg(feature = "semantic-reasoning")]
    fn handle_list_trust_policies(&self, args: serde_json::Value) -> CallToolResult {
        use crate::experimental::reasoning::trust_propagation::{
            MissingConfidencePolicy, TrustPolicy,
        };

        if let Err(e) = self.parse_args::<ListTrustPoliciesRequest>(args) {
            return e.into();
        }

        let view = self.db.list_trust_policies();
        let missing_str = |m: MissingConfidencePolicy| match m {
            MissingConfidencePolicy::Zero => "zero",
            MissingConfidencePolicy::Neutral => "neutral",
            MissingConfidencePolicy::Ignore => "ignore",
        };
        let policy_json = |p: &TrustPolicy| json!({ "combinator": p.combinator.as_str(), "missing": missing_str(p.missing) });
        let labels: Vec<serde_json::Value> = view
            .labels
            .iter()
            .map(|(label, policy)| json!({ "label": label, "policy": policy_json(policy) }))
            .collect();
        self.success_json(json!({
            "default": policy_json(&view.default),
            "labels": labels,
        }))
    }

    /// Handle the `audit_export` tool (Issue #3358).
    ///
    /// Produces a signed, offline-verifiable evidence artifact of an entity's
    /// complete bi-temporal history. The signing key is operator-
    /// provided out of band via the `ALETHEIADB_AUDIT_SIGNING_KEY` environment
    /// variable (a 32-byte hex seed); the secret is never returned or logged —
    /// only the public key travels in the artifact.
    fn handle_audit_export(&self, args: serde_json::Value) -> CallToolResult {
        self.parse_args(args)
            .and_then(|req| self.run_audit_export(req))
            .into_call_result()
    }

    fn run_audit_export(&self, req: AuditExportRequest) -> ToolResult<CallToolResult> {
        use crate::audit::{AuditScope, AuditSigningKey, ExportOptions, SIGNING_KEY_ENV};

        let scope = match req.entity_type.as_str() {
            "node" => AuditScope::node(self.node_id_arg(req.entity_id)?),
            "edge" => AuditScope::edge(self.edge_id_arg(req.entity_id)?),
            other => {
                return Err(self.invalid_argument(&format!(
                    "entity_type must be 'node' or 'edge', got '{other}'"
                )));
            }
        };

        // The signing key is a precondition supplied by the operator, not a
        // caller argument — a missing key is a FAILED_PRECONDITION, never a
        // silent unsigned export.
        let signing_key = AuditSigningKey::from_env(SIGNING_KEY_ENV).map_err(|_| {
            self.failed_precondition(&format!(
                "audit export requires an operator-provided signing key in the \
                 {SIGNING_KEY_ENV} environment variable (32-byte hex seed)"
            ))
        })?;

        let mut options =
            ExportOptions::new(req.database_id.unwrap_or_else(|| "aletheiadb".to_string()));
        if !req.redact_keys.is_empty() {
            options = options.redact(req.redact_keys);
        }

        match self.db.audit_export(scope, &signing_key, &options) {
            Ok(export) => Ok(match serde_json::to_value(&export) {
                Ok(artifact) => self.success_json(json!({
                    "artifact": artifact,
                    "public_key": signing_key.public_key().to_hex(),
                    "signature_scheme": export.signature.algorithm,
                    "hash_algorithm": export.chain.algorithm,
                    "entity_count": export.entity_count(),
                    "version_count": export.version_count(),
                    "chain_root": export.chain.root,
                })),
                Err(e) => self
                    .error_result(McpError::new(
                        McpErrorCode::Internal,
                        format!("failed to serialize artifact: {e}"),
                    ))
                    .into(),
            }),
            Err(crate::audit::AuditError::NoHistory(msg)) => Err(self.error_result(McpError::new(
                McpErrorCode::NotFound,
                format!("no exportable history: {msg}"),
            ))),
            Err(e @ crate::audit::AuditError::SchemeNotPermitted { .. }) => {
                Err(self.failed_precondition(&format!("audit export failed: {e}")))
            }
            Err(e) => Err(self.error_result(McpError::new(
                McpErrorCode::Internal,
                format!("audit export failed: {e}"),
            ))),
        }
    }

    /// Handle the `database_stats` tool (Issue #3222).
    ///
    /// Thin aggregator: delegates entirely to the public
    /// [`AletheiaDB::stats`] snapshot and serializes it — no storage logic
    /// lives here. The underlying getters are all O(1)/cached (see
    /// `src/db/stats.rs`), so this never triggers a version scan.
    ///
    /// `include_per_principal` gates the changefeed per-principal breakdown
    /// (Issue #3678): the scalar aggregates (`active_subscriptions`, the
    /// `#3368 resource_limits` counters, everything else) stay at the
    /// `database_stats` tool's `metrics` access tier, but the
    /// `changefeed.per_principal` identity list — which would let a
    /// lowest-privilege `metrics`/`reader` credential enumerate every other
    /// principal's id + live count — is **omitted** unless the caller is
    /// admin. Both surfaces route here: the MCP dispatch passes
    /// [`caller_is_admin`](Self::caller_is_admin) (session-derived), the HTTP
    /// route passes its own authenticated principal's admin-ness via
    /// [`database_stats_with_visibility`](Self::database_stats_with_visibility).
    fn handle_database_stats(
        &self,
        args: serde_json::Value,
        include_per_principal: bool,
    ) -> CallToolResult {
        // The tool takes no required arguments; clients may send no
        // `arguments` at all (surfaced here as JSON null) or an empty
        // object. Normalize null so both forms are accepted.
        let args = if args.is_null() {
            serde_json::Value::Object(serde_json::Map::new())
        } else {
            args
        };
        match self.parse_args::<DatabaseStatsRequest>(args) {
            Ok(_) => self.run_database_stats(include_per_principal),
            Err(e) => e.into(),
        }
    }

    fn run_database_stats(&self, include_per_principal: bool) -> CallToolResult {
        match serde_json::to_value(self.db.stats()) {
            Ok(mut value) => {
                // Surface the Issue #3368 over-limit termination counters
                // alongside the storage-layer stats. Additive: the
                // `DatabaseStats` struct and storage layer are untouched; these
                // are MCP-surface atomics folded in here. Row-cap breaches are
                // NOT terminations (they self-disclose via `truncated`/
                // `has_more`), so there is deliberately no row counter.
                if let Some(obj) = value.as_object_mut() {
                    let snap = self.limit_counters.snapshot();
                    // Engine-lane counters (Issue #3368 engine lane): terminations
                    // from the executor's cooperative `ResourceGuardIterator`
                    // (the `query` tool's memory budget + cooperative timeout, and
                    // every Rust-API `db.query()....with_*` caller). A distinct
                    // family from the MCP-surface atoms above, nested under
                    // `engine` so the two are never conflated or double-counted.
                    let engine = self.db.query_limit_counters();
                    obj.insert(
                        "resource_limits".to_string(),
                        json!({
                            "timeout_terminations": snap.wall_clock_timeout,
                            "byte_cap_terminations": snap.result_bytes,
                            "memory_terminations": snap.memory_bytes,
                            "override_rejections": snap.override_rejected,
                            "engine": {
                                "timeout_terminations": engine.wall_clock_timeout,
                                "row_cap_terminations": engine.result_rows,
                                "memory_terminations": engine.memory_bytes,
                                "override_rejections": engine.override_rejected,
                            },
                        }),
                    );
                }
                // Admin-gate the per-principal changefeed identity roster
                // (Issue #3678). For a non-admin caller the whole
                // `changefeed.per_principal` key is removed — not emptied — so
                // the response carries NO other principal's identity, while the
                // scalar `changefeed.active_subscriptions` aggregate remains
                // for monitoring at the metrics tier. Expressed as a single
                // `if let` over a combinator to avoid a nested (collapsible)
                // `if` without introducing a `let`-chain.
                if let Some(changefeed) = (!include_per_principal)
                    .then(|| {
                        value
                            .get_mut("changefeed")
                            .and_then(serde_json::Value::as_object_mut)
                    })
                    .flatten()
                {
                    changefeed.remove("per_principal");
                }
                self.success_json(value)
            }
            Err(e) => self
                .error_result(McpError::new(
                    McpErrorCode::Internal,
                    format!("Failed to serialize database stats: {e}"),
                ))
                .into(),
        }
    }

    /// Handle the `verify_chain` tool (Issue #3351): verify the tamper-evident
    /// provenance hash chain — full, entity-scoped, or against an exported
    /// anchor. Read-only; when the chain is not enabled the request is a
    /// structured `FAILED_PRECONDITION` (never a silent empty pass).
    fn handle_verify_chain(&self, args: serde_json::Value) -> CallToolResult {
        let args = if args.is_null() {
            serde_json::Value::Object(serde_json::Map::new())
        } else {
            args
        };
        self.parse_args(args)
            .and_then(|req| self.run_verify_chain(req))
            .into_call_result()
    }

    fn run_verify_chain(&self, req: VerifyChainRequest) -> ToolResult<CallToolResult> {
        use crate::provenance_chain::EntityKind;

        // Precedence: anchor extension > entity-scoped > full.
        let (verification, scope) = if let Some(anchor_value) = req.against {
            let anchor: crate::provenance_chain::ChainHead = serde_json::from_value(anchor_value)
                .map_err(|e| {
                self.invalid_argument(&format!(
                    "`against` is not a valid exported chain head (as returned by \
                         export_chain_head): {e}"
                ))
            })?;
            let verification = self
                .db
                .verify_chain_against(&anchor)
                .map_err(|e| self.chain_not_enabled(e))?;
            (verification, "anchor")
        } else if req.entity_kind.is_some() || req.id.is_some() {
            let kind = match req.entity_kind.as_deref() {
                Some(k) => match k.trim().to_ascii_lowercase().as_str() {
                    "node" => EntityKind::Node,
                    "edge" => EntityKind::Edge,
                    other => {
                        return Err(self.invalid_argument(&format!(
                            "entity_kind must be 'node' or 'edge', got '{other}'"
                        )));
                    }
                },
                None => {
                    return Err(
                        self.invalid_argument("entity_kind is required when `id` is supplied")
                    );
                }
            };
            let id = req.id.ok_or_else(|| {
                self.invalid_argument("`id` is required when `entity_kind` is supplied")
            })?;
            let verification = self
                .db
                .verify_entity_chain(kind, id)
                .map_err(|e| self.chain_not_enabled(e))?;
            (verification, "entity")
        } else {
            let verification = self
                .db
                .verify_chain()
                .map_err(|e| self.chain_not_enabled(e))?;
            (verification, "full")
        };

        Ok(self.success_json(json!({
            "scope": scope,
            "passed": verification.passed,
            "head_seq": verification.head_seq,
            "head_digest": verification.head_digest_hex,
            "earliest_broken_seq": verification.earliest_broken_seq,
            "reason": verification.reason,
            "transactions_checked": verification.transactions_checked,
        })))
    }

    /// Handle the `export_chain_head` tool (Issue #3351): export the current
    /// chain head as an external anchor for offline storage and later
    /// fork/rollback detection via `verify_chain`'s `against` argument.
    fn handle_export_chain_head(&self, args: serde_json::Value) -> CallToolResult {
        let args = if args.is_null() {
            serde_json::Value::Object(serde_json::Map::new())
        } else {
            args
        };
        if let Err(e) = self.parse_args::<ExportChainHeadRequest>(args) {
            return e.into();
        }

        match self.db.export_chain_head() {
            Ok(head) => match serde_json::to_value(&head) {
                Ok(value) => self.success_json(value),
                Err(e) => self
                    .error_result(McpError::new(
                        McpErrorCode::Internal,
                        format!("Failed to serialize chain head: {e}"),
                    ))
                    .into(),
            },
            Err(e) => self.chain_not_enabled(e).into(),
        }
    }

    /// Map the "chain not enabled" database error (Issue #3351) to a structured
    /// `FAILED_PRECONDITION` so a caller learns the chain must be enabled for
    /// this data dir rather than misreading a bare failure.
    fn chain_not_enabled(&self, e: crate::core::error::Error) -> ToolError {
        self.failed_precondition(&e.to_string())
    }

    fn handle_hybrid_query(&self, args: serde_json::Value) -> CallToolResult {
        self.hybrid_query_args(args).into_call_result()
    }

    fn hybrid_query_args(&self, args: serde_json::Value) -> ToolResult<CallToolResult> {
        // Issue #3349 (PR3d): the read scope is parsed and validated first, so
        // an unknown namespace is NOT_FOUND (an empty list INVALID_ARGUMENT)
        // even on the single-node paths that don't route through the
        // scope-validating executor.
        let scope = self.hybrid_scope(&args.get("namespace").cloned())?;
        // Issue #3348: the optional provenance filter.
        let prov_filter = self.parse_provenance_filter(&args)?;
        // Issue #3372: the optional fusion policy (feature-gated). When
        // present, results are re-ranked by the fused score and each carries a
        // `score_breakdown`; omitting it is unchanged.
        #[cfg(feature = "semantic-retrieval-fusion")]
        let fusion_policy = self.parse_fusion_policy(&args)?;
        let req: HybridQueryRequest = self.parse_args(args)?;
        self.run_hybrid_query(
            req,
            HybridFilters {
                scope,
                prov_filter,
                #[cfg(feature = "semantic-retrieval-fusion")]
                fusion_policy,
            },
        )
    }

    /// Parse a `hybrid_query` namespace scope (omitted ⇒ `default` only,
    /// `"all"` ⇒ no filter) and check that every named namespace exists.
    fn hybrid_scope(
        &self,
        namespace: &Option<serde_json::Value>,
    ) -> ToolResult<crate::core::namespace::NamespaceScope> {
        let scope = self.parse_opt_scope(namespace)?.unwrap_or_default();
        self.db
            .validate_scope(&scope)
            .map_err(|e| self.db_error(e))?;
        Ok(scope)
    }

    /// Refuse a `hybrid_query` argument that the rest of the request leaves
    /// without effect, so that it is never silently ignored (Issue #4118).
    fn check_hybrid_arguments(&self, req: &HybridQueryRequest) -> ToolResult<()> {
        let unread = [
            (
                "traverse_edge",
                req.traverse_edge.is_some(),
                "start_node_id",
                req.start_node_id.is_some(),
            ),
            (
                "traverse_depth",
                req.traverse_depth.is_some(),
                "traverse_edge",
                req.traverse_edge.is_some(),
            ),
            (
                "top_k",
                req.top_k.is_some(),
                "query_embedding",
                req.query_embedding.is_some(),
            ),
            (
                "vector_property",
                req.vector_property.is_some(),
                "query_embedding",
                req.query_embedding.is_some(),
            ),
        ]
        .into_iter()
        .find(|(_, given, _, needed)| *given && !needed);
        match unread {
            Some((field, _, needs, _)) => {
                Err(self.invalid_argument(&format!("`{field}` has no effect without `{needs}`")))
            }
            None => Ok(()),
        }
    }

    /// The time a `hybrid_query` reads at, or `None` for the current state. A
    /// missing dimension is `now`, as in the query planner.
    fn hybrid_as_of(
        &self,
        req: &HybridQueryRequest,
        now: Timestamp,
    ) -> ToolResult<Option<(Timestamp, Timestamp)>> {
        let parse = |name: &str, value: Option<&str>| {
            value
                .map(|v| self.parse_timestamp(v))
                .transpose()
                .map_err(|e| self.invalid_argument(&format!("Invalid {name}: {e}")))
        };
        let valid = parse("valid_time", req.valid_time.as_deref())?;
        let tx = parse("transaction_time", req.transaction_time.as_deref())?;
        Ok((valid.is_some() || tx.is_some()).then(|| (valid.unwrap_or(now), tx.unwrap_or(now))))
    }

    /// Check the vector arguments of a `hybrid_query` and settle how many
    /// candidates to rank.
    fn hybrid_ranking(
        &self,
        req: &HybridQueryRequest,
        filters: &HybridFilters,
    ) -> ToolResult<Option<HybridRanking>> {
        let Some(embedding) = req.query_embedding.as_deref() else {
            return Ok(None);
        };
        let property = req.vector_property.as_deref().unwrap_or("embedding");
        let Some(index) = self
            .db
            .list_vector_indexes()
            .into_iter()
            .find(|index| index.property_name == property)
        else {
            return Err(self.failed_precondition(&format!(
                "Vector index not enabled for property '{property}'. Use enable_vector_index first."
            )));
        };
        self.validate_embedding_dimensions(embedding, property)
            .map_err(|e| self.invalid_argument(&e))?;

        let k = req.top_k.unwrap_or(DEFAULT_VECTOR_K).clamp(1, MAX_VECTOR_K);
        // Issue #3348 (AC6): the provenance filter runs on the ranked rows, so
        // rank the whole candidate horizon and cut to `top_k` afterwards.
        #[allow(unused_mut)]
        let mut fetch = if filters.prov_filter.is_some() {
            MAX_VECTOR_K
        } else {
            k
        };
        #[cfg(feature = "semantic-retrieval-fusion")]
        if filters.fusion_policy.is_some() {
            // Issue #3372 (MED-2): the fused score needs a similarity in [0,1].
            if let Some(err) = self.fusion_metric_precondition(property) {
                return Err(err);
            }
            // Issue #3372 (HIGH-1): rank the fused horizon, so that a far but
            // high-trust candidate can still win.
            fetch = fetch.max(crate::db::fusion::fused_horizon(k).min(MAX_VECTOR_K));
        }
        Ok(Some(HybridRanking {
            embedding: Arc::from(embedding),
            property: property.to_owned(),
            index_metric: index.distance_metric,
            k,
            fetch,
        }))
    }

    /// Run a `hybrid_query`. Every argument applies to every entry point
    /// (Issue #4118):
    ///
    /// 1. Candidates: the start node or its traversal, else the nodes with
    ///    `filter_label`, else every node with an embedding. All of them are
    ///    read at the as-of time, when the request has one.
    /// 2. Filters: namespace scope, `filter_label`, provenance.
    /// 3. Ranking: by `query_embedding`, to the best `top_k`.
    /// 4. Page: the first `limit` rows.
    fn run_hybrid_query(
        &self,
        req: HybridQueryRequest,
        filters: HybridFilters,
    ) -> ToolResult<CallToolResult> {
        let now = time::now();
        let as_of = self.hybrid_as_of(&req, now)?;
        if req.start_node_id.is_none()
            && req.query_embedding.is_none()
            && req.filter_label.is_none()
        {
            return Err(self.invalid_argument(
                "Must specify either start_node_id, query_embedding, or filter_label",
            ));
        }
        self.check_hybrid_arguments(&req)?;
        let ranking = self.hybrid_ranking(&req, &filters)?;
        let ctx = HybridContext {
            filters,
            include_vectors: req.include_vectors.unwrap_or(false),
            // One request-scoped wallclock for every entity in the response
            // (Issue #3391).
            now,
            as_of,
        };
        let limit = req
            .limit
            .unwrap_or(DEFAULT_RESULT_LIMIT)
            .min(MAX_RESULT_LIMIT);
        let page = ranking.as_ref().map_or(limit, |r| r.k.min(limit));

        let mut results = match &ranking {
            // The vector index holds the current embeddings only.
            Some(ranking) if req.start_node_id.is_none() && as_of.is_none() => {
                self.hybrid_index_search(ranking, req.filter_label.as_deref(), &ctx)?
            }
            _ => self.hybrid_execute(&req, ranking.as_ref(), page, &ctx)?,
        };
        // Issue #3372: fuse before the page is cut, so that a high-trust
        // candidate below the similarity-only page still surfaces.
        self.fuse_hybrid(&mut results, &ctx);
        results.truncate(page);

        let mut fields = json!({ "count": results.len() });
        if let Some(ranking) = &ranking {
            fields["vector_property"] = json!(ranking.property);
        }
        if as_of.is_some() {
            fields["temporal_query"] = json!({
                "valid_time": req.valid_time,
                "transaction_time": req.transaction_time
            });
            if req.start_node_id.is_none() {
                fields["sampled"] = json!(self.db.as_of_scan_is_capped());
            }
        }
        let mut result = self.success_page(fields, "results", &results)?;
        ReadPoints::at(as_of).attach_to(&mut result);
        Ok(result)
    }

    /// The nodes whose current embedding is nearest to the query, best first.
    ///
    /// The scope and the label are tested inside the index search, which
    /// widens until it has enough matches. The provenance filter then drops
    /// rows without changing their order.
    fn hybrid_index_search(
        &self,
        ranking: &HybridRanking,
        label: Option<&str>,
        ctx: &HybridContext,
    ) -> ToolResult<Vec<HybridQueryResult>> {
        let ranked = self
            .db
            .find_similar_in_labeled_scoped(
                &ranking.property,
                &ranking.embedding,
                ranking.fetch,
                label,
                &ctx.filters.scope,
            )
            .map_err(|e| self.db_error(e))?;
        Ok(ranked
            .into_iter()
            .filter_map(|(id, score)| {
                // A node deleted since the search is not a result.
                let node = self.db.get_node(id).ok()?;
                self.hybrid_result(&node, Some(score), None, ctx)
            })
            .collect())
    }

    /// Run the `hybrid_query` shapes that the query engine answers: a start
    /// node, a traversal, a label scan, and any of them at a past time.
    ///
    /// The rows come back ranked when there is a `ranking`. The engine applies
    /// the scope at the source and at each hop (Issue #3349, PR3d).
    fn hybrid_execute(
        &self,
        req: &HybridQueryRequest,
        ranking: Option<&HybridRanking>,
        page: usize,
        ctx: &HybridContext,
    ) -> ToolResult<Vec<HybridQueryResult>> {
        let label = req.filter_label.as_ref();
        let mut ops = Vec::new();
        // The one-node path of a request that does not traverse.
        let mut lone_path = None;
        if let Some(start_id) = req.start_node_id {
            // Bare StorageError text verbatim — see the note on the other
            // ID-validation sites.
            let start = NodeId::new(start_id).map_err(|e| self.invalid_argument(&e.to_string()))?;
            ops.push(QueryOp::StartNode(start));
            if let Some(edge) = &req.traverse_edge {
                let depth = req
                    .traverse_depth
                    .unwrap_or(1)
                    .clamp(1, MAX_TRAVERSAL_DEPTH);
                ops.push(QueryOp::TraverseOut {
                    label: Some(edge.clone()),
                    depth: TraversalDepth::Exact(depth),
                });
                // Results are nodes: parallel edges to one node give it once.
                ops.push(QueryOp::Distinct);
            } else {
                lone_path = Some(vec![start_id]);
            }
            ops.extend(label.cloned().map(QueryOp::FilterLabel));
        } else {
            ops.push(QueryOp::ScanNodes {
                label: label.cloned(),
            });
        }
        if let Some(ranking) = ranking {
            self.check_hybrid_rank_metric(ranking.index_metric)?;
            ops.push(QueryOp::RankBySimilarity {
                embedding: Arc::clone(&ranking.embedding),
                top_k: Some(ranking.fetch),
                property_key: Some(ranking.property.clone()),
                // The metric of the index, so that both orders agree. The
                // planner refuses an index with a custom metric.
                metric: None,
                threshold: None,
                score_alias: None,
            });
        } else if ctx.filters.prov_filter.is_none() {
            ops.push(QueryOp::Limit(page));
        }

        let query = Query {
            ops,
            temporal_context: ctx.as_of.map(|(vt, tt)| TemporalContext::as_of(vt, tt)),
            hints: QueryHints::default(),
            scope: Some(ctx.filters.scope.clone()),
            limits: None,
            time_range_error: None,
        };
        let rows = self.db.execute_query(query).map_err(|e| self.db_error(e))?;
        // Without a ranking the engine limit is off under a provenance filter,
        // so stop at the page here (Issue #3348).
        let wanted = ranking.map_or(page, |r| r.fetch);
        let mut results = Vec::new();
        for row in rows {
            if results.len() >= wanted {
                break;
            }
            let row = row.map_err(|e| self.db_error(e))?;
            let EntityResult::Node(node) = row.entity else {
                continue;
            };
            results.extend(self.hybrid_result(&node, row.score, lone_path.clone(), ctx));
        }
        Ok(results)
    }

    /// Refuse to rank rows outside the vector index when only the index can
    /// compute its metric.
    fn check_hybrid_rank_metric(&self, metric: DistanceMetric) -> ToolResult<()> {
        if exact_metric(metric).is_some() {
            return Ok(());
        }
        Err(self.failed_precondition(&format!(
            "hybrid_query cannot combine query_embedding with start_node_id or a past time \
             on a {metric:?} index: only cosine, euclidean and dot_product indexes can rank \
             these rows"
        )))
    }

    /// One node as a `hybrid_query` result, or `None` when the provenance of
    /// the version read fails the filter (Issue #3348).
    fn hybrid_result(
        &self,
        node: &crate::core::Node,
        similarity_score: Option<f32>,
        traversal_path: Option<Vec<u64>>,
        ctx: &HybridContext,
    ) -> Option<HybridQueryResult> {
        let node = self.node_to_response(node, ctx.include_vectors, ctx.now);
        ctx.passes_provenance(&node).then(|| HybridQueryResult {
            node,
            similarity_score,
            traversal_path,
            timestamp: ctx.as_of.map(|(valid, _)| valid.wallclock().to_string()),
            score_breakdown: None,
        })
    }

    /// Re-rank `results` by the fused score when the request carries a fusion
    /// policy (Issue #3372). Without one, or without the feature, it does
    /// nothing.
    fn fuse_hybrid(&self, results: &mut Vec<HybridQueryResult>, ctx: &HybridContext) {
        #[cfg(feature = "semantic-retrieval-fusion")]
        if let Some(policy) = ctx.filters.fusion_policy.as_ref() {
            self.apply_fusion_to_hybrid(results, policy, ctx.as_of);
        }
        #[cfg(not(feature = "semantic-retrieval-fusion"))]
        let _ = (results, ctx);
    }

    /// Reject a non-Cosine vector index for a provenance-weighted fused search
    /// (Issue #3372). Fusion's similarity term assumes an already-`[0,1]` score,
    /// true only for Cosine; a Euclidean/dot index would silently distort the
    /// fused score. Returns the structured `FAILED_PRECONDITION`
    /// (`FusionError::UnsupportedMetric`) when the queried property's index uses
    /// another metric, else `None`. Shared by the `find_similar` and
    /// `hybrid_query` fused paths.
    #[cfg(feature = "semantic-retrieval-fusion")]
    fn fusion_metric_precondition(&self, property_name: &str) -> Option<ToolError> {
        if let Some(info) = self
            .db
            .list_vector_indexes()
            .into_iter()
            .find(|i| i.property_name == property_name)
            && info.distance_metric != DistanceMetric::Cosine
        {
            return Some(self.failed_precondition(&format!(
                "provenance-weighted fusion requires a Cosine vector index; the index for '{}' \
                 uses {:?}, whose scores are not in [0,1] (v1 supports Cosine only)",
                property_name, info.distance_metric
            )));
        }
        None
    }

    /// Re-rank `results` by the provenance-weighted fused score (Issue #3372)
    /// and attach a `score_breakdown` to each. Confidence/recency are read from
    /// the version at the `as_of` coordinate when there is one (AC6), else from
    /// the current version. Recency is evaluated against the valid time of that
    /// coordinate, else `now`.
    #[cfg(feature = "semantic-retrieval-fusion")]
    fn apply_fusion_to_hybrid(
        &self,
        results: &mut Vec<HybridQueryResult>,
        policy: &crate::db::fusion::FusionPolicy,
        as_of: Option<(Timestamp, Timestamp)>,
    ) {
        let reference_now =
            as_of.map_or_else(|| time::now().wallclock(), |(valid, _)| valid.wallclock());
        let mut scored: Vec<(f64, HybridQueryResult)> = std::mem::take(results)
            .into_iter()
            .map(|mut r| {
                let (confidence, valid_from_micros, recency_defaulted) = NodeId::new(r.node.id)
                    .ok()
                    .map_or((None, 0, true), |id| self.hybrid_fusion_inputs(id, as_of));
                let recency = if recency_defaulted {
                    crate::db::fusion::DEFAULT_NEUTRAL_RECENCY
                } else {
                    policy.recency(reference_now, valid_from_micros)
                };
                let similarity = r.similarity_score.map_or(0.0, f64::from);
                let mut breakdown = policy.fuse(similarity, confidence, recency);
                breakdown.recency_defaulted = recency_defaulted;
                r.score_breakdown = Some(Self::fusion_breakdown_to_json(&breakdown));
                (breakdown.fused, r)
            })
            .collect();
        scored.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.node.id.cmp(&b.1.node.id))
        });
        *results = scored.into_iter().map(|(_, r)| r).collect();
    }

    /// Resolve a hybrid result node's fusion inputs (Issue #3372) from the
    /// version at the `as_of` coordinate (AC6), or from the current version.
    #[cfg(feature = "semantic-retrieval-fusion")]
    fn hybrid_fusion_inputs(
        &self,
        id: NodeId,
        as_of: Option<(Timestamp, Timestamp)>,
    ) -> (Option<f64>, i64, bool) {
        let version_id = if let Some((vt, tt)) = as_of {
            match self.db.get_node_at_time(id, vt, tt) {
                Ok(node) => node.current_version,
                Err(_) => return (None, 0, true),
            }
        } else {
            match self.db.get_node(id) {
                Ok(node) => node.current_version,
                Err(_) => return (None, 0, true),
            }
        };
        self.node_fusion_inputs(version_id)
    }

    // ========================================================================
    // Declarative query tool (read-only Cypher / AQL) -- Issue #3213
    // ========================================================================

    /// Build a structured query-tool error payload.
    ///
    /// Distinct `kind`s let an LLM self-correct on retry: `invalid_request`,
    /// `read_only_violation`, `language_unavailable`, `parse_error`,
    /// `unsupported_construct`, `invalid_params`, `runtime_error`.
    ///
    /// The `kind` field is the query tool's own published contract (Issue
    /// #3213) and is preserved verbatim; the uniform `code`/`retriable`
    /// fields (Issue #3234) are added additively, derived from `kind`.
    fn query_error(
        &self,
        kind: &str,
        message: &str,
        clause: Option<&str>,
        language: Option<&str>,
    ) -> CallToolResult {
        let (code, retriable) = query_kind_classification(kind);
        self.query_error_classified(kind, code, retriable, message, clause, language)
    }

    /// The `read_only_violation` refusal for a statement whose `clause` would
    /// mutate state. Shared by the text guard and the parsed-plan check so
    /// both refuse with the same payload.
    fn read_only_violation(&self, clause: &str, language: &str) -> CallToolResult {
        self.query_error(
            "read_only_violation",
            &format!(
                "The `query` tool is read-only; the `{clause}` clause would mutate state and is \
                 rejected before execution."
            ),
            Some(clause),
            Some(language),
        )
    }

    /// [`query_error`](Self::query_error) with an explicit `code`/`retriable`
    /// classification, for callers that can classify more precisely than the
    /// kind-derived default (e.g. a `runtime_error` caused by a timeout is
    /// `UNAVAILABLE`/retriable rather than `INTERNAL`).
    fn query_error_classified(
        &self,
        kind: &str,
        code: McpErrorCode,
        retriable: bool,
        message: &str,
        clause: Option<&str>,
        language: Option<&str>,
    ) -> CallToolResult {
        let mut obj = serde_json::Map::new();
        obj.insert("kind".to_string(), json!(kind));
        obj.insert("code".to_string(), json!(code.as_str()));
        obj.insert("retriable".to_string(), json!(retriable));
        obj.insert("message".to_string(), json!(message));
        if let Some(clause) = clause {
            obj.insert("clause".to_string(), json!(clause));
        }
        if let Some(language) = language {
            obj.insert("language".to_string(), json!(language));
        }
        CallToolResult::error(vec![ContentBlock::text(
            json!({ "error": serde_json::Value::Object(obj) }).to_string(),
        )])
    }

    /// [`query_error_classified`](Self::query_error_classified) plus a
    /// structured `details` object (Issue #3368): the resource-limit errors
    /// carry `details: {dimension, limit, consumed?}` (or `{dimension,
    /// requested, ceiling}` for a rejected override) so an LLM can read the
    /// violated dimension and its bound and self-correct without parsing the
    /// human message.
    fn query_error_with_details(
        &self,
        kind: &str,
        code: McpErrorCode,
        retriable: bool,
        message: &str,
        language: Option<&str>,
        details: serde_json::Value,
    ) -> CallToolResult {
        let mut obj = serde_json::Map::new();
        obj.insert("kind".to_string(), json!(kind));
        obj.insert("code".to_string(), json!(code.as_str()));
        obj.insert("retriable".to_string(), json!(retriable));
        obj.insert("message".to_string(), json!(message));
        if let Some(language) = language {
            obj.insert("language".to_string(), json!(language));
        }
        obj.insert("details".to_string(), details);
        CallToolResult::error(vec![ContentBlock::text(
            json!({ "error": serde_json::Value::Object(obj) }).to_string(),
        )])
    }

    /// Map an engine error from query execution into a structured query-tool error.
    fn map_query_error(&self, error: crate::core::error::Error, language: &str) -> CallToolResult {
        use crate::core::error::{Error, QueryError};
        use crate::core::namespace::NamespaceError;
        match error {
            Error::Query(QueryError::SyntaxError { message }) => {
                self.query_error("parse_error", &message, None, Some(language))
            }
            // Issue #3349 (PR3d): a namespace scope error surfaces through the
            // query envelope carrying `details.namespace` (the offending name),
            // so a caller self-corrects exactly as on the structured scoped read
            // tools. All namespace errors are caller faults (non-retriable).
            Error::Namespace(ns_err) => {
                let (kind, code, details) = match &ns_err {
                    NamespaceError::NotFound { namespace } => (
                        "runtime_error",
                        McpErrorCode::NotFound,
                        json!({ "namespace": namespace }),
                    ),
                    NamespaceError::InvalidName { name, .. } => (
                        "invalid_params",
                        McpErrorCode::InvalidArgument,
                        json!({ "namespace": name }),
                    ),
                    // Issue #3349: a programmatic scope colliding with an
                    // in-query `USE / IN NAMESPACE` clause is a malformed
                    // *request* (the caller specified the scope in two
                    // conflicting places) — `invalid_request`, not
                    // `unsupported_construct` (the clause IS supported now).
                    // No `details.namespace` is carried: the message and
                    // details must never disclose an isolation boundary.
                    NamespaceError::ScopeConflict => (
                        "invalid_request",
                        McpErrorCode::InvalidArgument,
                        serde_json::Value::Null,
                    ),
                    NamespaceError::AlreadyExists { .. }
                    | NamespaceError::ReservedPropertyKey { .. }
                    | NamespaceError::Immutable => (
                        "invalid_params",
                        McpErrorCode::InvalidArgument,
                        serde_json::Value::Null,
                    ),
                };
                let message = Error::Namespace(ns_err).to_string();
                self.query_error_with_details(kind, code, false, &message, Some(language), details)
            }
            Error::Query(QueryError::UnsupportedFeature { feature }) => self.query_error(
                "unsupported_construct",
                &format!("Unsupported query construct: {feature}"),
                None,
                Some(language),
            ),
            Error::Query(QueryError::InvalidParameter { parameter, reason }) => self.query_error(
                "invalid_params",
                &format!("Invalid parameter '{parameter}': {reason}"),
                None,
                Some(language),
            ),
            // A type mismatch is a caller-repairable argument fault (e.g. a
            // provenance accessor compared to the wrong type, `confidence(r) =
            // 'high'`, Issue #3354a) -- surface it as `invalid_params` per the
            // query tool's structured-error contract, never a silent empty
            // result.
            Error::Query(QueryError::TypeMismatch { expected, actual }) => self.query_error(
                "invalid_params",
                &format!("Type mismatch: expected {expected}, got {actual}"),
                None,
                Some(language),
            ),
            Error::Query(QueryError::ExecutionError { message }) => {
                self.query_error("runtime_error", &message, None, Some(language))
            }
            // A per-query engine-lane resource limit was breached mid-drain
            // (Issue #3368 cooperative enforcement): the executor's
            // `ResourceGuardIterator` aborted the scan cooperatively rather
            // than letting it run to completion. Surfaced with the same
            // structured `details.{dimension, limit, consumed}` shape the
            // MCP-surface timeout/byte-cap builders already use, so a caller
            // branches on `details.dimension` identically regardless of
            // which layer (MCP-surface or engine) caught the breach.
            // `retriable` is threaded straight from the engine error: `true`
            // only for the wall-clock dimension (a read-only re-run is
            // safe), `false` for the memory-budget dimension (a re-run
            // deterministically breaches again).
            Error::Query(QueryError::ResourceExhausted {
                dimension,
                limit,
                consumed,
                retriable,
            }) => {
                let message = Error::Query(QueryError::ResourceExhausted {
                    dimension,
                    limit,
                    consumed,
                    retriable,
                })
                .to_string();
                self.query_error_with_details(
                    "runtime_error",
                    McpErrorCode::ResourceExhausted,
                    retriable,
                    &message,
                    Some(language),
                    json!({
                        "dimension": dimension,
                        "limit": limit,
                        "consumed": consumed,
                    }),
                )
            }
            // Anything else keeps kind "runtime_error" (the tool's own
            // contract) but classifies code/retriable from the actual error,
            // so e.g. a timeout is UNAVAILABLE/retriable, not INTERNAL.
            other => {
                let classified = McpError::from_db_error(&other);
                self.query_error_classified(
                    "runtime_error",
                    classified.code(),
                    classified.is_retriable(),
                    &other.to_string(),
                    None,
                    Some(language),
                )
            }
        }
    }

    /// Convert JSON parameter bindings into Cypher parameter values.
    #[cfg(feature = "cypher")]
    fn json_to_cypher_params(
        &self,
        params: Option<&HashMap<String, serde_json::Value>>,
    ) -> std::result::Result<HashMap<String, crate::cypher::CypherParameterValue>, (String, String)>
    {
        use crate::cypher::CypherParameterValue;
        let mut out = HashMap::new();
        let Some(map) = params else {
            return Ok(out);
        };
        for (key, value) in map {
            let pv = match value {
                serde_json::Value::Null => CypherParameterValue::Null,
                serde_json::Value::Bool(b) => CypherParameterValue::Bool(*b),
                serde_json::Value::Number(n) => {
                    // Check is_f64() first so that JSON floats (e.g. 1.0) are not
                    // silently coerced to Int by as_i64(), which would succeed for
                    // whole-number floats in some representations.
                    if n.is_f64() {
                        CypherParameterValue::Float(n.as_f64().unwrap())
                    } else if let Some(i) = n.as_i64() {
                        CypherParameterValue::Int(i)
                    } else if let Some(f) = n.as_f64() {
                        CypherParameterValue::Float(f)
                    } else {
                        return Err((key.clone(), "unsupported numeric value".to_string()));
                    }
                }
                serde_json::Value::String(s) => CypherParameterValue::String(s.clone()),
                serde_json::Value::Array(arr) => {
                    if arr.is_empty() {
                        return Err((
                            key.clone(),
                            "array parameters must not be empty; embeddings require at least \
                             one dimension"
                                .to_string(),
                        ));
                    }
                    let mut floats = Vec::with_capacity(arr.len());
                    for element in arr {
                        match element.as_f64() {
                            Some(f) => floats.push(f as f32),
                            None => {
                                return Err((
                                    key.clone(),
                                    "array parameters must contain only numbers (numeric arrays \
                                     are treated as embeddings)"
                                        .to_string(),
                                ));
                            }
                        }
                    }
                    CypherParameterValue::Embedding(Arc::from(floats))
                }
                serde_json::Value::Object(_) => {
                    return Err((
                        key.clone(),
                        "object parameters are not supported".to_string(),
                    ));
                }
            };
            out.insert(key.clone(), pv);
        }
        Ok(out)
    }

    fn handle_query(&self, args: serde_json::Value) -> CallToolResult {
        // Extract language early so it can appear in error payloads even when
        // full deserialization fails (language is not yet known at that point).
        let raw_language = args
            .get("language")
            .and_then(|v| v.as_str())
            .map(|s| s.to_ascii_lowercase());

        // A continuation token carries the whole request (Issue #3360).
        if let Some(token) = args.get("cursor").and_then(|v| v.as_str()) {
            return self.resume_query(token);
        }
        let scan = match self.query_scan_arg(&args) {
            Ok(scan) => scan,
            Err(result) => return result.into(),
        };

        // Issue #3349: real declarative (AQL/Cypher) namespace scoping. Parse the
        // optional `namespace` read scope as the *programmatic* scope `P`. It is
        // kept as an `Option` (NOT collapsed to `default` here): the executor's
        // `reconcile_namespace_scope` distinguishes an omitted parameter (`None`
        // — let any in-query `USE / IN NAMESPACE` clause govern, else the
        // fail-closed `default` namespace) from an explicit one (`Some` — a hard
        // ceiling that must match any in-query clause). `"all"` imposes no
        // filter. Captured before `args` is consumed by deserialization;
        // validated (unknown ns ⇒ NOT_FOUND, empty list ⇒ INVALID_ARGUMENT)
        // inside the scoped executor.
        let scope = match self.parse_opt_scope(&args.get("namespace").cloned()) {
            Ok(s) => s,
            Err(result) => return result.into(),
        };

        let req: QueryRequest = match serde_json::from_value(args) {
            Ok(r) => r,
            Err(e) => {
                return self.query_error(
                    "invalid_request",
                    &format!("Invalid arguments: {e}"),
                    None,
                    raw_language.as_deref(),
                );
            }
        };

        self.run_query(req, scope, scan).into_call_result()
    }

    /// The `query` tool after its arguments are parsed: the language,
    /// read-only and limit checks, then the timed execution. `scan` is set for
    /// a page of a cursor scan.
    fn run_query(
        &self,
        req: QueryRequest,
        scope: Option<crate::core::namespace::NamespaceScope>,
        scan: Option<QueryScan>,
    ) -> ToolResult<CallToolResult> {
        let language = req.language.to_ascii_lowercase();
        if language != "cypher" && language != "aql" {
            return Err(self
                .query_error(
                    "invalid_request",
                    &format!(
                        "Unsupported query language '{}'. Use \"cypher\" or \"aql\".",
                        req.language
                    ),
                    None,
                    Some(&language),
                )
                .into());
        }

        // Read-only guard: reject mutating statements BEFORE any execution.
        // Runs for every language so the tool can never write, even if the
        // grammars later gain write support.
        // The Cypher arm of `execute_query_core` checks the parsed plan again.
        if let Some(clause) = detect_mutating_clause(&req.query) {
            return Err(self.read_only_violation(clause, &language).into());
        }

        // Resolve the per-query resource limits (Issue #3368): fold the server
        // defaults, operator ceilings, and the per-call `limits` override. An
        // override that exceeds a ceiling is rejected up front, BEFORE any
        // execution, as a structured `invalid_params`/INVALID_ARGUMENT error
        // whose `details` name the dimension, the requested value, and the
        // ceiling so the caller can shrink and retry.
        let effective = self
            .query_limits
            .effective(req.limits.as_ref())
            .map_err(|over| {
                self.limit_counters.record_override_rejected();
                self.query_error_with_details(
                    "invalid_params",
                    McpErrorCode::InvalidArgument,
                    false,
                    &format!(
                        "Per-call {} limit override ({}) exceeds the operator ceiling ({}).",
                        over.dimension.as_str(),
                        over.requested,
                        over.ceiling,
                    ),
                    Some(&language),
                    json!({
                        "dimension": over.dimension.as_str(),
                        "requested": over.requested,
                        "ceiling": over.ceiling,
                    }),
                )
            })?;

        // The caller's own `limit` param keeps its existing contract (default
        // 100, absolute hard cap `MAX_RESULT_LIMIT`); the effective row cap
        // tightens it further when configured. With default limits the two are
        // equal, so behavior is unchanged.
        let requested = req
            .limit
            .unwrap_or(DEFAULT_RESULT_LIMIT)
            .min(MAX_RESULT_LIMIT);
        let row_limit = if effective.max_result_rows > 0 {
            requested.min(effective.max_result_rows)
        } else {
            requested
        };

        Ok(self.run_query_under_timeout(effective, language, req, row_limit, scope, scan))
    }

    /// Run the `query` tool's execution under the effective wall-clock timeout
    /// (Issue #3368).
    ///
    /// When `timeout_ms` is `0` (unlimited), the query runs inline with no
    /// overhead. Otherwise it runs on a worker thread raced against the
    /// deadline: if the deadline elapses first the caller gets a prompt,
    /// structured `RESOURCE_EXHAUSTED` timeout error (retriable — the `query`
    /// tool is read-only, so a tightened retry is always sound). Mirroring the
    /// HTTP `/query` surface, the underlying computation is **not** cancelled
    /// (it runs to completion on its thread and is then discarded); this bounds
    /// the caller's wait without engine-level cooperative cancellation, which
    /// is the query-executor lane's concern. The read-only guard has already
    /// run, so a discarded computation can never leave a partial write.
    fn run_query_under_timeout(
        &self,
        effective: EffectiveQueryLimits,
        language: String,
        req: QueryRequest,
        row_limit: usize,
        scope: Option<crate::core::namespace::NamespaceScope>,
        scan: Option<QueryScan>,
    ) -> CallToolResult {
        let execute = move |server: &Self, language: &str| match scan {
            Some(scan) => {
                server.execute_query_scan(effective, language, &req, row_limit, &scope, scan)
            }
            None => server.execute_query_core(effective, language, &req, row_limit, &scope),
        };
        if effective.timeout_ms == 0 {
            // Inline (unlimited-timeout) path: no worker thread is used, so
            // the in-flight guard does not apply (Issue #3368).
            return execute(self, &language);
        }

        // Bounded in-flight-query DoS guard (Issue #3368): the timeout race
        // occupies a detached, non-cancellable worker; without a cap a caller
        // could pile up thousands of still-running expensive queries. Acquire a
        // slot before taking a worker; at the cap, reject with a retriable
        // UNAVAILABLE rather than starting yet another worker.
        let cap = self.query_limits.max_in_flight_queries;
        let guard = match self.try_acquire_in_flight(cap) {
            Some(guard) => guard,
            None => return self.in_flight_capacity_error(&language, cap),
        };

        let server = self.clone();
        let lang = language.clone();
        let outcome =
            self.race_deadline(effective.timeout_ms, guard, move || execute(&server, &lang));
        match outcome {
            RaceOutcome::Completed(result) => result,
            RaceOutcome::TimedOut => self.wall_clock_timeout_error(&language, effective.timeout_ms),
            RaceOutcome::WorkerDied => self.worker_died_error(&language),
        }
    }

    /// Try to reserve a slot in the bounded in-flight-query pool (Issue #3368).
    ///
    /// Returns `Some(guard)` on success (the guard releases the slot on drop),
    /// or `None` when the pool is already at `cap` (the caller then rejects the
    /// query). A `cap` of `0` means unbounded — a slot is always granted (still
    /// accounted, so [`AletheiaMcpServer`] can observe the live count). Uses a
    /// CAS loop so a spurious over-count can never leak a slot.
    fn try_acquire_in_flight(&self, cap: usize) -> Option<InFlightGuard> {
        let mut current = self.in_flight_queries.load(Ordering::Acquire);
        loop {
            if cap != 0 && current >= cap {
                return None;
            }
            match self.in_flight_queries.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(InFlightGuard {
                        counter: Arc::clone(&self.in_flight_queries),
                    });
                }
                Err(actual) => current = actual,
            }
        }
    }

    /// Race a computation `f` against a wall-clock deadline (Issue #3368).
    ///
    /// Returns [`RaceOutcome::Completed`] if `f` finished within `timeout_ms`,
    /// [`RaceOutcome::TimedOut`] if the deadline elapsed first, or
    /// [`RaceOutcome::WorkerDied`] if the worker's sender was dropped without a
    /// result (a panic in `f` or anything it calls) — the latter is reported as
    /// a non-retriable INTERNAL error rather than a retriable timeout, so a
    /// deterministic panic can never masquerade as an infinitely-retriable
    /// timeout.
    ///
    /// `f` runs on a [`WorkerPool`] thread and is **not** cancelled on timeout — it
    /// runs to completion and its result is discarded — so the caller's wait is
    /// bounded without engine-level cancellation (mirroring the HTTP `/query`
    /// surface). `f` must therefore be free of externally-visible side effects
    /// that would be unsafe to discard; the `query` tool's read-only guard runs
    /// before this, so a discarded query can never leave a partial write.
    /// `guard` is moved into the worker so its in-flight slot is released when
    /// the WORKER finishes (not when the caller times out).
    fn race_deadline<F>(&self, timeout_ms: u64, guard: InFlightGuard, f: F) -> RaceOutcome
    where
        F: FnOnce() -> CallToolResult + Send + 'static,
    {
        let (reply, rx) = std::sync::mpsc::channel();
        self.workers.submit(Job {
            slot: guard,
            run: Box::new(f),
            reply,
        });
        match rx.recv_timeout(std::time::Duration::from_millis(timeout_ms)) {
            Ok(result) => RaceOutcome::Completed(result),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => RaceOutcome::TimedOut,
            // The sender dropped without sending — the worker panicked, or the
            // OS refused to start one. Do NOT treat this as a timeout.
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => RaceOutcome::WorkerDied,
        }
    }

    /// Build the structured worker-died error (Issue #3368): the timeout-race
    /// worker's sender dropped without a result, i.e. the computation panicked.
    /// Reported as a non-retriable `INTERNAL` (kind `runtime_error`) — a
    /// deterministic panic must not be retried forever as a "timeout". Carries
    /// no engine-internal detail (no secret/panic payload) beyond the fact of
    /// the failure. Not counted as a timeout termination.
    fn worker_died_error(&self, language: &str) -> CallToolResult {
        self.query_error_classified(
            "runtime_error",
            McpErrorCode::Internal,
            false,
            "The query worker terminated unexpectedly before producing a result (internal \
             error). This is not a timeout; retrying the identical query is unlikely to help.",
            None,
            Some(language),
        )
    }

    /// Build the structured in-flight-capacity error (Issue #3368): the bounded
    /// worker pool is full, so the query was rejected instead of starting yet
    /// another non-cancellable worker. Retriable `UNAVAILABLE` — the caller
    /// should back off and retry once load subsides.
    fn in_flight_capacity_error(&self, language: &str, cap: usize) -> CallToolResult {
        self.query_error_with_details(
            "runtime_error",
            McpErrorCode::Unavailable,
            true,
            &format!(
                "The server is at its cap of {cap} concurrently executing timed queries and \
                 cannot admit another right now. Retry with backoff, or run without a wall-clock \
                 timeout only in a trusted/embedded deployment.",
            ),
            Some(language),
            json!({
                "reason": "in_flight_query_cap",
                "max_in_flight_queries": cap,
            }),
        )
    }

    /// Build the structured wall-clock-timeout error and record the termination
    /// (Issue #3368). `retriable: true` — the `query` tool is read-only, so a
    /// tightened retry is always sound.
    fn wall_clock_timeout_error(&self, language: &str, timeout_ms: u64) -> CallToolResult {
        self.limit_counters
            .record_termination(LimitDimension::WallClockTimeout);
        self.query_error_with_details(
            "runtime_error",
            McpErrorCode::ResourceExhausted,
            true,
            &format!(
                "Query exceeded the wall-clock timeout of {timeout_ms} ms and was terminated. \
                 Retry with a narrower query (smaller depth/LIMIT/time window) or a larger \
                 `limits.timeout_ms` (up to the operator ceiling).",
            ),
            Some(language),
            json!({
                "dimension": LimitDimension::WallClockTimeout.as_str(),
                "limit": timeout_ms,
            }),
        )
    }

    /// Derive the engine-lane [`QueryResourceLimits`] (Issue #3368 engine
    /// core) that `execute_query_core` threads into the reconciled `_limited`
    /// entry points, from the MCP surface's already-resolved `effective`
    /// limits.
    ///
    /// **Deadline (cooperative timeout).** The caller-facing timeout is, and
    /// remains, [`race_deadline`](Self::race_deadline)'s deterministic
    /// `timeout_ms` race — every existing timeout test keeps observing exactly
    /// that boundary. This method computes a SEPARATE, LATER deadline
    /// (`engine_deadline_ms = timeout_ms + max(timeout_ms / 2, 100)`) handed to
    /// the executor's [`ResourceGuardIterator`](crate::query::executor::ResourceGuardIterator)
    /// so the DETACHED WORKER itself cooperatively self-cancels within a
    /// bounded grace period after the caller has already timed out, instead of
    /// running a (possibly pathological) query to completion on an abandoned
    /// thread. This releases the worker's CPU and its in-flight slot promptly
    /// (AC3 "releases its resources", AC8 neighbor protection) without
    /// changing what the caller observes. `timeout_ms == 0` (unlimited) yields
    /// `deadline: None`.
    ///
    /// **Memory.** `max_memory_bytes` is folded from the MCP-surface memory
    /// budget (`effective.max_query_memory_bytes`, default-off / `0` =
    /// unlimited under the default config — zero behavior change unless an
    /// operator opts in), enforced by the SAME `ResourceGuardIterator` via its
    /// real per-row [`estimate_row_bytes`](crate::query::limits::estimate_row_bytes)
    /// accounting during the drain — a cooperative, mid-scan enforcement
    /// distinct from (and additive to) the post-hoc serialized-response-size
    /// proxy [`enforce_memory_budget`](Self::enforce_memory_budget) applies to
    /// the wrapped read tools.
    ///
    /// **Rows.** Always `None` here: the `query` tool's existing
    /// `take_n(row_limit + 1)` / `truncated: true` contract already owns row
    /// truncation as a disclosed, successful response — turning that into an
    /// engine-level error would be a behavior change, not an addition.
    fn engine_query_limits(effective: EffectiveQueryLimits) -> QueryResourceLimits {
        let deadline = if effective.timeout_ms > 0 {
            let engine_deadline_ms = effective
                .timeout_ms
                .saturating_add(effective.timeout_ms.saturating_div(2).max(100));
            Some(Instant::now() + Duration::from_millis(engine_deadline_ms))
        } else {
            None
        };
        let max_memory_bytes = if effective.max_query_memory_bytes > 0 {
            Some(effective.max_query_memory_bytes)
        } else {
            None
        };
        QueryResourceLimits {
            deadline,
            max_rows: None,
            max_memory_bytes,
        }
    }

    /// Execute the query, collect up to `row_limit` rows (disclosing truncation
    /// via `truncated`), serialize, and enforce the effective result-byte cap
    /// (Issue #3368).
    ///
    /// The byte cap is a **protective**, fail-closed bound (over cap →
    /// `RESOURCE_EXHAUSTED`, non-retriable), enforced here BEFORE the response
    /// returns to [`dispatch_tool`](Self::dispatch_tool)'s #3353 token-budget
    /// shaper — so the two compose without double-truncation: a byte-cap breach
    /// short-circuits to an error (which the budget shaper passes through
    /// untouched), while a within-cap response is then optionally shaped by the
    /// caller's own token budget with the #3353 disclosed ladder.
    ///
    /// The declarative execution itself now runs under the engine-lane
    /// cooperative [`QueryResourceLimits`] derived by
    /// [`engine_query_limits`](Self::engine_query_limits) (Issue #3368): a
    /// breach surfaces as `Error::Query(QueryError::ResourceExhausted { .. })`,
    /// mapped by [`map_query_error`](Self::map_query_error) into the same
    /// structured `details.{dimension, limit, consumed}` envelope the
    /// MCP-surface timeout/byte-cap builders already use.
    fn execute_query_core(
        &self,
        effective: EffectiveQueryLimits,
        language: &str,
        req: &QueryRequest,
        row_limit: usize,
        scope: &Option<crate::core::namespace::NamespaceScope>,
    ) -> CallToolResult {
        let engine_limits = Self::engine_query_limits(effective);

        // Issue #3349: the query executes under the *reconciled* namespace read
        // scope. `scope` is the programmatic parameter `P` (`None` when omitted);
        // the executor's `reconcile_namespace_scope` folds it with any in-query
        // `USE / IN NAMESPACE` clause `C` (omitted+none ⇒ `default`-only,
        // omitted+clause ⇒ the clause, explicit ⇒ a ceiling that must match the
        // clause), then rides the `Query` IR into the same executor source-leaf
        // filter + traversal boundary the Rust builder uses.
        let execution = match language {
            "aql" => {
                if let Err(result) = self.refuse_aql_params(req) {
                    return result.into();
                }
                self.db
                    .execute_aql_reconciled_limited(&req.query, scope.clone(), engine_limits)
            }
            "cypher" => {
                #[cfg(feature = "cypher")]
                {
                    match self.plan_cypher_request(req) {
                        Ok(plan) => self.db.execute_cypher_execution_reconciled_limited(
                            plan,
                            scope.clone(),
                            engine_limits,
                        ),
                        Err(result) => return result.into(),
                    }
                }
                #[cfg(not(feature = "cypher"))]
                {
                    return self.cypher_unavailable();
                }
            }
            _ => unreachable!("language already validated above"),
        };

        let results = match execution {
            Ok(results) => results,
            Err(e) => return self.map_query_error(e, language),
        };

        let context = results.temporal_context().cloned();
        // Collect one extra row to detect (and report) truncation at the cap.
        let mut collected = match results.take_n(row_limit.saturating_add(1)) {
            Ok(rows) => rows,
            Err(e) => return self.map_query_error(e, language),
        };
        let truncated = collected.len() > row_limit;
        collected.truncate(row_limit);
        let read_points = self.query_read_points(context.as_ref(), &collected);
        let mut result = self.query_rows_response(
            effective,
            language,
            collected,
            truncated,
            serde_json::Map::new(),
        );
        read_points.attach_to(&mut result);
        result
    }

    /// When the rows of a query over `context` were read: the `AS OF` point, or
    /// for a time range the version that each row shows.
    fn query_read_points(
        &self,
        context: Option<&TemporalContext>,
        rows: &[crate::query::executor::QueryRow],
    ) -> ReadPoints {
        let Some(context) = context else {
            return ReadPoints::Current;
        };
        // The planner resolved both dimensions of an `AS OF`.
        if let Some(point) = context.valid_time_as_of.zip(context.transaction_time_as_of) {
            return ReadPoints::at(Some(point));
        }
        ReadPoints::Rows(
            rows.iter()
                .map(|row| self.version_point(&row.entity))
                .collect(),
        )
    }

    /// The first point at which the version in `entity` is the answer: the
    /// start of its valid time, when it was recorded.
    fn version_point(&self, entity: &EntityResult) -> Option<ReadPoint> {
        let metadata = match entity {
            EntityResult::Node(node) => {
                self.db.get_node_version_read_metadata(node.current_version)
            }
            EntityResult::Edge(edge) => {
                self.db.get_edge_version_read_metadata(edge.current_version)
            }
            EntityResult::NodeId(_) | EntityResult::EdgeId(_) | EntityResult::Null => return None,
        };
        let (_provenance, interval) = metadata.ok().flatten()?;
        Some(ReadPoint::new((
            interval.valid_time().start(),
            interval.transaction_time().start(),
        )))
    }

    /// Refuse `$param` bindings on an AQL statement.
    fn refuse_aql_params(&self, req: &QueryRequest) -> ToolResult<()> {
        if req.params.as_ref().is_none_or(|p| p.is_empty()) {
            return Ok(());
        }
        Err(self
            .query_error(
                "invalid_request",
                "AQL does not support parameter bindings; inline literal values or use language \
                 \"cypher\" with $params.",
                None,
                Some("aql"),
            )
            .into())
    }

    /// Bind the parameters of a Cypher statement, parse it, and refuse a
    /// write. The parsed plan is the final read-only check: a lexical trick can
    /// fool the text guard in `run_query`, but not the parser.
    #[cfg(feature = "cypher")]
    fn plan_cypher_request(
        &self,
        req: &QueryRequest,
    ) -> ToolResult<crate::cypher::CypherExecution> {
        let params =
            self.json_to_cypher_params(req.params.as_ref())
                .map_err(|(parameter, reason)| {
                    self.query_error(
                        "invalid_params",
                        &format!("Invalid parameter '{parameter}': {reason}"),
                        None,
                        Some("cypher"),
                    )
                })?;
        let plan = crate::cypher::plan_cypher_with_params(&req.query, params)
            .map_err(|e| self.map_query_error(e.into(), "cypher"))?;
        match plan.write_clause() {
            Some(clause) => Err(self.read_only_violation(clause, "cypher").into()),
            None => Ok(plan),
        }
    }

    #[cfg(not(feature = "cypher"))]
    fn cypher_unavailable(&self) -> CallToolResult {
        self.query_error(
            "language_unavailable",
            "Cypher support is not compiled in (enable the `cypher` feature). Use language \
             \"aql\" instead.",
            None,
            Some("cypher"),
        )
    }

    /// Serialize the rows of a `query` response and enforce the result-byte
    /// cap. `paging` holds the extra top-level fields of a cursor page.
    fn query_rows_response(
        &self,
        effective: EffectiveQueryLimits,
        language: &str,
        collected: Vec<crate::query::executor::QueryRow>,
        truncated: bool,
        paging: serde_json::Map<String, serde_json::Value>,
    ) -> CallToolResult {
        let rows = QueryRows {
            server: self,
            rows: &collected,
        };
        let columns = match rows.computed_columns() {
            Some(names) => computed_query_columns(&names),
            None => query_columns(),
        };
        let mut fields = paging;
        fields.insert("language".to_string(), json!(language));
        fields.insert("columns".to_string(), columns);
        fields.insert("row_count".to_string(), json!(collected.len()));
        fields.insert("truncated".to_string(), json!(truncated));
        let body = PageBody::new(serde_json::Value::Object(fields), "rows", &rows);

        // Protective result-byte cap (Issue #3368): printing stops at the cap,
        // so the text never holds more than the cap. Non-retriable -- the same
        // query would produce the same oversized result; the caller must
        // narrow it or raise `limits.max_response_bytes`.
        let cap = effective.max_response_bytes;
        match print_within(cap, &body) {
            Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
            Err(e) if e.is_io() => {
                self.result_bytes_error(language, rows.bytes_over(cap, &body), cap)
            }
            Err(e) => self.query_error(
                "runtime_error",
                &format!("Failed to serialize response: {e}"),
                None,
                Some(language),
            ),
        }
    }

    /// Build the structured result-byte-cap error and record the termination
    /// (Issue #3368). `consumed` is the measured (or provably-lower-bounded)
    /// serialized size, always `> cap`. Non-retriable `RESOURCE_EXHAUSTED`.
    fn result_bytes_error(&self, language: &str, consumed: usize, cap: usize) -> CallToolResult {
        self.limit_counters
            .record_termination(LimitDimension::ResultBytes);
        self.query_error_with_details(
            "runtime_error",
            McpErrorCode::ResourceExhausted,
            false,
            &format!(
                "Query response ({consumed} bytes) exceeds the result-byte cap of {cap} bytes. \
                 Narrow the query (smaller LIMIT / fewer returned properties) or raise \
                 `limits.max_response_bytes` (up to the operator ceiling).",
            ),
            Some(language),
            json!({
                "dimension": LimitDimension::ResultBytes.as_str(),
                "limit": cap,
                "consumed": consumed,
            }),
        )
    }

    /// Test-only accessor returning the names of all advertised tools.
    #[cfg(test)]
    pub(crate) fn list_tools_for_test(&self) -> Vec<String> {
        tool_definitions()
            .iter()
            .map(|tool| tool.name.to_string())
            .collect()
    }

    /// Test-only accessor returning the advertised input schema for a tool,
    /// so tests can pin schema contents (e.g. the apply_batch op variants)
    /// against silent drift.
    #[cfg(test)]
    pub(crate) fn tool_input_schema_for_test(&self, name: &str) -> Option<serde_json::Value> {
        tool_definitions()
            .iter()
            .find(|tool| tool.name == name)
            .map(|tool| serde_json::Value::Object((*tool.input_schema).clone()))
    }

    /// Test-only accessor returning the advertised description of a tool.
    #[cfg(test)]
    pub(crate) fn tool_description_for_test(&self, name: &str) -> Option<String> {
        tool_definitions()
            .iter()
            .find(|tool| tool.name == name)
            .and_then(|tool| tool.description.as_ref().map(ToString::to_string))
    }

    /// Dispatch a tool call by name to its handler.
    ///
    /// Shared between [`ServerHandler::call_tool`] and tests so that every
    /// advertised tool (including ones added later) can be driven through the
    /// exact same dispatch table the MCP transport uses — e.g. the
    /// registry-driven error-shape test iterates [`tool_definitions`] and
    /// calls this for each tool, guaranteeing new tools are automatically
    /// covered by the structured-error contract (Issue #3234).
    ///
    /// # Authentication & authorization (Issue #3350)
    ///
    /// This is the single enforcement point for the MCP surface: the session
    /// credential is (re-)verified and the tool's access class checked
    /// against the principal's role **before** any handler runs — including
    /// before tool-name resolution, so an unknown tool name cannot bypass
    /// authentication or probe the tool inventory. The per-tool public Rust
    /// methods (e.g. [`get_node`](Self::get_node)) are the embedded API and
    /// are not gated — a Rust caller already holds the `Arc<AletheiaDB>`.
    pub(crate) fn dispatch_tool(&self, name: &str, args: serde_json::Value) -> CallToolResult {
        if let Err(err) = self.auth.authorize_tool(name) {
            return self.error_result(err).into();
        }
        // Read-only replica enforcement (Issue #3355, Slice A). Runs after
        // authorization (so an unauthenticated/unauthorized caller still
        // gets the uniform auth error first) but before any handler: a
        // write/admin-class tool called against a replica-role node is
        // refused uniformly here, regardless of which handler would have
        // run. Read and Metrics-class tools (including an unclassified/
        // unknown tool name) are unaffected.
        if self.db.is_replica()
            && matches!(
                tool_access_class(name),
                Some(AccessClass::Write | AccessClass::Admin)
            )
        {
            return self.error_result(read_only_replica_error()).into();
        }
        // An `as_of_*` key the tool does not take is an error, not a key to
        // drop: the caller would read current state as history (Issue #4045).
        if let Some(err) = as_of_guard::refuse_unsupported(name, &args) {
            return self.error_result(err).into();
        }
        // A write drops no argument either: it would commit a fact that differs
        // from the one the caller sent.
        if let Some(err) = unknown_argument::refuse_unknown(name, &args) {
            return self.error_result(err).into();
        }
        // Token-budget-aware response shaping (Issue #3353). For the read tools
        // listed in `BUDGETABLE_READ_TOOLS`, an optional `max_response_tokens` /
        // `max_response_bytes` shapes the successful response to fit the stated
        // budget with a disclosed truncation contract. Omitting the budget
        // parameters leaves behavior completely unchanged.
        if is_budgetable_read_tool(name) {
            match budget::parse_budget(&args, self.max_priority_properties) {
                Ok(Some(budget_req)) => {
                    // Retain the original arguments so the rung-4 truncation
                    // handle can emit a concrete resume call (Issue #3353
                    // F1/F5).
                    let orig_args = args.clone();
                    // Resource limits (#3368) run first — the byte cap short-
                    // circuits an oversized response to an error before the
                    // #3353 budget shaper sees it — so a within-cap response is
                    // what gets shaped to the caller's token budget.
                    let result = self.dispatch_read_tool_limited(name, args);
                    return self.apply_budget(name, result, &budget_req, &orig_args);
                }
                Ok(None) => {}
                Err(err) => return self.error_result(err).into(),
            }
        }
        let mut result = self.dispatch_read_tool_limited(name, args);
        // Only the budget shaper reads the row positions and the read time.
        PagePositions::strip(&mut result);
        ReadPoints::strip(&mut result);
        result
    }

    /// Apply the parsed token budget to a handler's result. Errors pass through
    /// untouched; a successful object response is shaped to fit and
    /// re-serialized, or replaced with the structured `INVALID_ARGUMENT`
    /// too-small-budget error (Issue #3353 AC6). Non-object / non-JSON success
    /// payloads cannot degrade along the entity ladder but are still held to the
    /// byte cap with a disclosed truncation marker — the "guaranteed to fit"
    /// contract is unconditional (Issue #3353 F6).
    fn apply_budget(
        &self,
        name: &str,
        mut result: CallToolResult,
        budget_req: &budget::BudgetRequest,
        args: &serde_json::Value,
    ) -> CallToolResult {
        let positions = PagePositions::take_from(&mut result);
        let read = match positions.as_ref().and_then(PagePositions::snapshot) {
            Some(snapshot) => ReadPoints::at(Some(snapshot)),
            None => ReadPoints::take_from(&mut result),
        };
        if result.is_error.unwrap_or(false) {
            return result;
        }
        let text = Self::extract_text(result);
        let value: serde_json::Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            // Non-JSON payload: still enforce the byte cap on the raw text.
            Err(_) => {
                return match budget::enforce_raw_cap(text, budget_req) {
                    Ok(capped) => self.success_json(serde_json::Value::String(capped)),
                    Err(err) => self.error_result(err).into(),
                };
            }
        };
        if !value.is_object() {
            // JSON scalar/array: not shapeable along the entity ladder, but the
            // serialized form is still capped so an unbounded array cannot
            // bypass the budget.
            let serialized =
                serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
            if serialized.len() as u64 <= budget_req.effective_bytes() {
                return self.success_json(value);
            }
            return match budget::enforce_raw_cap(serialized, budget_req) {
                Ok(capped) => self.success_json(serde_json::Value::String(capped)),
                Err(err) => self.error_result(err).into(),
            };
        }
        let had_cursor = value.get("cursor").is_some();
        let source = PageSource {
            tool: name,
            args,
            rows: PageRows::new(positions, &self.cursors),
            read,
        };
        let shaped = budget::shape_response(value, budget_req, &source).and_then(|shaped| {
            // A cut gave a cursor to a page that had none, so its scan needs a
            // live-cursor slot.
            if let PageRows::Cursor(cursor) = &source.rows
                && !had_cursor
                && shaped.get("cursor").is_some()
            {
                cursor.register()?;
            }
            Ok(shaped)
        });
        match shaped {
            Ok(shaped) => self.success_json(shaped),
            Err(err) => self.error_result(err).into(),
        }
    }

    /// The tool-name dispatch table shared between the budgeted and unbudgeted
    /// paths.
    fn dispatch_read_tool(&self, name: &str, args: serde_json::Value) -> CallToolResult {
        match name {
            "get_node" => self.handle_get_node(args),
            "create_node" => self.handle_create_node(args),
            "update_node" => self.handle_update_node(args),
            "delete_node" => self.handle_delete_node(args),
            "retract_node" => self.handle_retract_node(args),
            "retract_edge" => self.handle_retract_edge(args),
            "delete_node_cascade" => self.handle_delete_node_cascade(args),
            "list_nodes" => self.handle_list_nodes(args),
            "count_nodes" => self.handle_count_nodes(args),
            "get_edge" => self.handle_get_edge(args),
            "create_edge" => self.handle_create_edge(args),
            "update_edge" => self.handle_update_edge(args),
            "delete_edge" => self.handle_delete_edge(args),
            "apply_batch" => self.handle_apply_batch(args),
            "list_edges" => self.handle_list_edges(args),
            "count_edges" => self.handle_count_edges(args),
            "get_outgoing_edges" => self.handle_get_outgoing_edges(args),
            "get_incoming_edges" => self.handle_get_incoming_edges(args),
            "traverse" => self.handle_traverse(args),
            "find_similar" => self.handle_find_similar(args),
            // Embedding generation & text semantic search (Issue #2906).
            "embed_query" => self.handle_embed_query(args),
            "embed_text" => self.handle_embed_text(args),
            "semantic_search" => self.handle_semantic_search(args),
            "create_node_with_embedding" => self.handle_create_node_with_embedding(args),
            "update_node_embedding" => self.handle_update_node_embedding(args),
            // Semantic-search analysis tools (Issue #2907). Advertised and
            // dispatched unconditionally (Design A); the handler bodies gate on
            // the `semantic-search` feature.
            "semantic_path" => self.handle_semantic_path(args),
            "concept_analogy" => self.handle_concept_analogy(args),
            "concept_mean" => self.handle_concept_mean(args),
            "find_duplicate_candidates" => self.handle_find_duplicate_candidates(args),
            "semantic_horizon" => self.handle_semantic_horizon(args),
            "context_aspects" => self.handle_context_aspects(args),
            "enable_vector_index" => self.handle_enable_vector_index(args),
            "list_vector_indexes" => self.handle_list_vector_indexes(args),
            "enable_property_index" => self.handle_enable_property_index(args),
            "drop_property_index" => self.handle_drop_property_index(args),
            "list_property_indexes" => self.handle_list_property_indexes(args),
            "enable_unique_constraint" => self.handle_enable_unique_constraint(args),
            "list_unique_constraints" => self.handle_list_unique_constraints(args),
            "get_node_at_time" => self.handle_get_node_at_time(args),
            "get_edge_at_time" => self.handle_get_edge_at_time(args),
            "find_nodes_at_time" => self.handle_find_nodes_at_time(args),
            "list_changes" => self.handle_list_changes(args),
            "await_changes" => self.reauthorize_after_wait(self.handle_await_changes(args, None)),
            "get_node_at_valid_time" => self.handle_get_node_at_valid_time(args),
            "get_node_at_transaction_time" => self.handle_get_node_at_transaction_time(args),
            "get_node_history" => self.handle_get_node_history(args),
            "diff_node_versions" => self.handle_diff_node_versions(args),
            "get_edge_at_valid_time" => self.handle_get_edge_at_valid_time(args),
            "get_edge_at_transaction_time" => self.handle_get_edge_at_transaction_time(args),
            "get_edge_history" => self.handle_get_edge_history(args),
            "diff_edge_versions" => self.handle_diff_edge_versions(args),
            // Belief-revision audit (Issue #3362). Advertised and dispatched
            // unconditionally (Design A); the handler body gates on the
            // `semantic-temporal` feature.
            "get_belief_revisions" => self.handle_get_belief_revisions(args),
            // Temporal drift-alarm management (Issue #3367). Advertised and
            // dispatched unconditionally (Design A); handler bodies gate on the
            // `semantic-temporal` feature.
            "create_drift_monitor" => self.handle_create_drift_monitor(args),
            "list_drift_monitors" => self.handle_list_drift_monitors(args),
            "delete_drift_monitor" => self.handle_delete_drift_monitor(args),
            "query_drift_alarms" => self.handle_query_drift_alarms(args),
            "resolve_drift_alarm" => self.handle_resolve_drift_alarm(args),
            // Contradiction genealogy (Issue #3352).
            "contradiction_genealogy" => self.handle_contradiction_genealogy(args),
            "find_contradictions" => self.handle_find_contradictions(args),
            // Counterfactual replay (Issue #3357).
            "counterfactual_replay" => self.handle_counterfactual_replay(args),
            // Trust propagation (Issue #3382). Handler bodies gate on the
            // `semantic-reasoning` feature.
            "trust_breakdown" => self.handle_trust_breakdown(args),
            "list_trust_policies" => self.handle_list_trust_policies(args),
            "hybrid_query" => self.handle_hybrid_query(args),
            "query" => self.handle_query(args),
            "get_schema" => self.handle_get_schema(args),
            "temporal_extent" => self.handle_temporal_extent(args),
            "lineage_upstream" => self.handle_lineage_upstream(args),
            "lineage_downstream" => self.handle_lineage_downstream(args),
            "audit_export" => self.handle_audit_export(args),
            "database_stats" => self.handle_database_stats(args, self.caller_is_admin()),
            "verify_chain" => self.handle_verify_chain(args),
            "export_chain_head" => self.handle_export_chain_head(args),
            // Namespace management (Issue #3349, PR3b).
            "create_namespace" => self.handle_create_namespace(args),
            "list_namespaces" => self.handle_list_namespaces(args),
            "describe_namespace" => self.handle_describe_namespace(args),
            // GDPR crypto-shred — ADMIN-class (Issue #3359, Slice 4b).
            "designate_subject" => self.handle_designate_subject(args),
            "erase_subject" => self.handle_erase_subject(args),
            _ => self
                .error_result(
                    McpError::new(McpErrorCode::NotFound, format!("Unknown tool: {name}"))
                        .details(json!({ "tool": name })),
                )
                .into(),
        }
    }

    /// Dispatch a read tool under the per-query resource limits (Issue #3368
    /// residue): the wall-clock timeout and the result-byte cap, reusing the
    /// exact machinery the `query` tool self-enforces (the timeout thread-race,
    /// the bounded in-flight-worker DoS guard, and the structured
    /// `RESOURCE_EXHAUSTED` error builders + termination counters).
    ///
    /// Tools not in [`RESOURCE_LIMITED_READ_TOOLS`] — including `query`, which
    /// self-enforces inline — pass straight through to
    /// [`dispatch_read_tool`](Self::dispatch_read_tool) unchanged. For the
    /// covered tools this resolves the server-default effective limits (no
    /// per-call override in v1):
    ///
    /// - **Timeout.** The zero-overhead inline path (no worker, no clone,
    ///   no in-flight guard) applies **only when the effective timeout is `0`**
    ///   — i.e. the `disabled()` config. Under the *default* config the
    ///   effective timeout is 30_000 ms (not 0), so each covered call takes the
    ///   timeout-race worker path (reserve an in-flight slot — rejected
    ///   `UNAVAILABLE` at the cap — then race the handler against the deadline
    ///   on a detached worker, exactly like the `query` tool): a `TimedOut`
    ///   outcome maps to the retriable `RESOURCE_EXHAUSTED` timeout error, a
    ///   `WorkerDied` (panic) outcome to the non-retriable INTERNAL error. The
    ///   response bytes are unchanged versus a bare `dispatch_read_tool`, but
    ///   the handoff to a [`WorkerPool`] thread and back is real overhead on
    ///   cheap reads such as `get_node_at_time`. `benches/mcp_timed_reads.rs`
    ///   measures it.
    /// - **Byte cap.** A *non-error* response is then held to the effective
    ///   response-byte cap post-hoc (see
    ///   [`enforce_result_byte_cap`](Self::enforce_result_byte_cap)); errors
    ///   pass through untouched.
    ///
    /// Ordering (Issue #3360 / #3353): the cursor page is resolved inside the
    /// handler, the resource byte cap is applied here, and the #3353 token
    /// budget shaper (in [`dispatch_tool`](Self::dispatch_tool)) then runs
    /// *after* on the within-cap response — never before the cap.
    fn dispatch_read_tool_limited(&self, name: &str, args: serde_json::Value) -> CallToolResult {
        if !is_resource_limited_read_tool(name) {
            return self.dispatch_read_tool(name, args);
        }

        // No per-call override for these tools in v1, so `effective(None)` is
        // infallible (an override is the only thing that can be rejected). Fall
        // back defensively to "unlimited" rather than `unwrap`, keeping the
        // production path panic-free per the coding standards.
        let eff = self
            .query_limits
            .effective(None)
            .unwrap_or_else(|_| EffectiveQueryLimits::unlimited());
        let cap = eff.max_response_bytes;
        let mem_cap = eff.max_query_memory_bytes;

        let result = if eff.timeout_ms == 0 {
            // Inline (unlimited-timeout) fast path: no worker thread, no guard,
            // no clone — zero overhead over a bare `dispatch_read_tool` call.
            self.dispatch_read_tool(name, args)
        } else {
            let in_flight_cap = self.query_limits.max_in_flight_queries;
            let guard = match self.try_acquire_in_flight(in_flight_cap) {
                Some(guard) => guard,
                None => return self.in_flight_capacity_error(name, in_flight_cap),
            };
            let server = self.clone();
            let tool = name.to_string();
            match self.race_deadline(eff.timeout_ms, guard, move || {
                server.dispatch_read_tool(&tool, args)
            }) {
                RaceOutcome::Completed(result) => result,
                RaceOutcome::TimedOut => {
                    return self.read_tool_timeout_error(name, eff.timeout_ms).into();
                }
                RaceOutcome::WorkerDied => return self.worker_died_error(name),
            }
        };

        let result = self.enforce_result_byte_cap(name, result, cap);
        self.enforce_memory_budget(name, result, mem_cap)
    }

    /// Enforce the result-byte cap on a resource-limited read tool's response
    /// (Issue #3368 residue), post-hoc.
    ///
    /// A `cap` of `0` (unlimited) and any error response pass straight through.
    /// Otherwise, if the serialized response text exceeds `cap`, the response is
    /// replaced with the structured non-retriable `RESOURCE_EXHAUSTED`
    /// result-byte error (which also records the termination counter); a
    /// within-cap response is returned unchanged. The single text content item
    /// each read handler produces *is* the serialized JSON response, so its
    /// byte length is the response size — measured in place without consuming
    /// the result, so a within-cap response is returned byte-for-byte identical.
    fn enforce_result_byte_cap(
        &self,
        name: &str,
        result: CallToolResult,
        cap: usize,
    ) -> CallToolResult {
        if cap == 0 || result.is_error.unwrap_or(false) {
            return result;
        }
        let len = result
            .content
            .first()
            .and_then(|c| c.as_text().map(|t| t.text.len()))
            .unwrap_or(0);
        if len > cap {
            return self.read_tool_byte_cap_error(name, len, cap).into();
        }
        result
    }

    /// Enforce the estimated-memory budget on a resource-limited read tool's
    /// response (Issue #3368 memory-budget dimension), post-hoc and default-off.
    ///
    /// A `mem_cap` of `0` (unlimited — the default config) and any error
    /// response pass straight through, so this is a no-op unless an operator
    /// opts in. Otherwise the working-memory proxy is estimated as the
    /// serialized response length scaled by [`MEMORY_WORKING_SET_EXPANSION`]:
    /// the in-RAM materialized representation that produced the response (parsed
    /// entities, property maps, vectors, hashmap/enum/capacity overhead) is a
    /// documented multiple of the compact serialized JSON. If that estimate
    /// exceeds `mem_cap`, the response is replaced with the non-retriable
    /// `RESOURCE_EXHAUSTED` / `memory_bytes` error (recording the termination
    /// counter). This is an honest *proxy*, not true per-task allocation
    /// accounting — the same class of post-hoc honesty as the byte cap; see the
    /// design note in `docs/guides/mcp-query-tool.md`.
    fn enforce_memory_budget(
        &self,
        name: &str,
        result: CallToolResult,
        mem_cap: usize,
    ) -> CallToolResult {
        if mem_cap == 0 || result.is_error.unwrap_or(false) {
            return result;
        }
        let len = result
            .content
            .first()
            .and_then(|c| c.as_text().map(|t| t.text.len()))
            .unwrap_or(0);
        let estimated = len.saturating_mul(MEMORY_WORKING_SET_EXPANSION);
        if estimated > mem_cap {
            return self.read_tool_memory_error(name, estimated, mem_cap).into();
        }
        result
    }

    /// Tool-agnostic wall-clock-timeout error for the six wrapped read tools
    /// (Issue #3368 residue).
    ///
    /// Unlike the `query` tool's
    /// [`wall_clock_timeout_error`](Self::wall_clock_timeout_error) — whose
    /// `kind: "runtime_error"` and `language` fields are meaningful for a query
    /// *language* — these tools are not a query language and expose no per-call
    /// `limits` override in v1. Reusing the query builder would emit a
    /// semantically wrong `language: "<toolname>"`, a spurious `kind`, and
    /// remediation telling the caller to raise `limits.timeout_ms`, which they
    /// cannot set. This emitter instead produces the neutral #3234 envelope
    /// (`{error:{code,message,retriable,details}}` — no `kind`, no `language`)
    /// with tool-neutral remediation. Records the `WallClockTimeout`
    /// termination exactly once; retriable, since these tools are read-only so
    /// a narrower retry is always sound.
    fn read_tool_timeout_error(&self, name: &str, timeout_ms: u64) -> ToolError {
        self.limit_counters
            .record_termination(LimitDimension::WallClockTimeout);
        self.error_result(
            McpError::new(
                McpErrorCode::ResourceExhausted,
                format!(
                    "Tool '{name}' exceeded the wall-clock timeout of {timeout_ms} ms; narrow \
                     the request (smaller depth/limit/time window) and retry."
                ),
            )
            .retriable(true)
            .details(json!({
                "dimension": LimitDimension::WallClockTimeout.as_str(),
                "limit": timeout_ms,
            })),
        )
    }

    /// Tool-agnostic result-byte-cap error for the six wrapped read tools
    /// (Issue #3368 residue). The neutral #3234 counterpart to the `query`
    /// tool's [`result_bytes_error`](Self::result_bytes_error): no `kind`, no
    /// `language`, and no unactionable `limits.max_response_bytes` advice (these
    /// tools have no per-call override). Records the `ResultBytes` termination
    /// exactly once; non-retriable — the same request yields the same oversized
    /// response, so the caller must narrow it.
    fn read_tool_byte_cap_error(&self, name: &str, consumed: usize, cap: usize) -> ToolError {
        self.limit_counters
            .record_termination(LimitDimension::ResultBytes);
        self.error_result(
            McpError::new(
                McpErrorCode::ResourceExhausted,
                format!(
                    "Tool '{name}' response of {consumed} bytes exceeded the {cap}-byte cap; \
                     narrow the request (smaller depth/limit/k) and retry."
                ),
            )
            .retriable(false)
            .details(json!({
                "dimension": LimitDimension::ResultBytes.as_str(),
                "limit": cap,
                "consumed": consumed,
            })),
        )
    }

    /// Tool-agnostic estimated-memory-budget error for the wrapped read tools
    /// (Issue #3368 memory-budget dimension). The neutral #3234 counterpart to
    /// [`read_tool_byte_cap_error`](Self::read_tool_byte_cap_error): no `kind`,
    /// no `language`, no per-call `limits` advice. `consumed` is the *estimated*
    /// working-memory proxy (a documented multiple of the serialized size), not
    /// a measured allocation. Records the `Memory` termination exactly once;
    /// non-retriable — the same request materializes the same estimate, so the
    /// caller must narrow it.
    fn read_tool_memory_error(&self, name: &str, consumed: usize, cap: usize) -> ToolError {
        self.limit_counters
            .record_termination(LimitDimension::Memory);
        self.error_result(
            McpError::new(
                McpErrorCode::ResourceExhausted,
                format!(
                    "Tool '{name}' estimated working memory of {consumed} bytes exceeded the \
                     {cap}-byte memory budget; narrow the request (smaller depth/limit/k) and \
                     retry."
                ),
            )
            .retriable(false)
            .details(json!({
                "dimension": LimitDimension::Memory.as_str(),
                "limit": cap,
                "consumed": consumed,
            })),
        )
    }
}

/// In-memory expansion factor for the Issue #3368 memory-budget proxy.
///
/// The working-set memory used to materialize a read response (parsed graph
/// entities, `PropertyMap` hashmaps, `Vec<f32>` embeddings, `String` keys, plus
/// capacity slack and enum/hashmap overhead) is empirically a small multiple of
/// the compact serialized JSON that leaves the seam. `4×` is the documented v1
/// estimate of that multiple; it is a fixed constant, not response-shape
/// adaptive (a Lane-2 follow-up). See the design note in
/// `docs/guides/mcp-query-tool.md`.
pub(crate) const MEMORY_WORKING_SET_EXPANSION: usize = 4;

/// The read tools that honor the Issue #3353 token budget (`max_response_tokens`
/// / `max_response_bytes`). Kept as a single source of truth so the dispatch
/// path, the schema-documentation path, and the CI conformance sweep cannot
/// drift apart.
pub(crate) const BUDGETABLE_READ_TOOLS: &[&str] = &[
    "get_node",
    "list_nodes",
    "get_edge",
    "list_edges",
    "get_outgoing_edges",
    "get_incoming_edges",
    "traverse",
    "find_similar",
    "semantic_search",
    "hybrid_query",
    "query",
    "find_nodes_at_time",
    "get_node_history",
    "get_schema",
    // Belief-revision audit (Issue #3362) — array-returning read, enrolled in
    // the token budget for parity with its `get_node_history` sibling (#3353).
    "get_belief_revisions",
    // Deferred MCP-registry batch reads (Issue #3367 / #3352 / #3382) — each has
    // a budgetable sibling and can return large arrays/trees, so budgetable.
    // `counterfactual_replay` is deliberately EXCLUDED (its AC8 `counterfactual:
    // true` marker must never be stripped by budget-ladder truncation), and
    // `list_trust_policies` is small/bounded (like `list_vector_indexes`).
    "list_drift_monitors",
    "query_drift_alarms",
    "contradiction_genealogy",
    "find_contradictions",
    "trust_breakdown",
    // Semantic-search analysis tools (Issue #2907) — all read-only and
    // potentially large, so budgetable.
    "semantic_path",
    "concept_analogy",
    "concept_mean",
    "find_duplicate_candidates",
    "semantic_horizon",
    "context_aspects",
];

/// Does this tool honor the token budget parameters (Issue #3353)?
pub(crate) fn is_budgetable_read_tool(name: &str) -> bool {
    BUDGETABLE_READ_TOOLS.contains(&name)
}

/// The read tools whose responses are governed by the per-query resource
/// limits (Issue #3368 residue): the wall-clock timeout and the result-byte
/// cap. The `query` tool self-enforces the same limits inline (see
/// [`AletheiaMcpServer::handle_query`]) and is deliberately *not* listed here,
/// so it is never double-wrapped. Kept as a single source of truth so the
/// dispatch wrapper and any future schema/documentation path cannot drift.
///
/// v1 scope (Lane-2 follow-ups deferred): these tools honor only the server
/// **defaults** — there is no per-call `limits` override for them (unlike the
/// `query` tool), no memory-budget dimension, and no engine-level cooperative
/// cancellation; the timed computation runs to completion on a detached worker
/// and its result is discarded on timeout (identical to the `query` tool's
/// non-cancellable race). The byte cap is enforced **post-hoc** on the fully
/// serialized response (the `query` tool's incremental row-by-row guard is not
/// reused here); a within-cap response is then optionally shaped by the #3353
/// token budget.
pub(crate) const RESOURCE_LIMITED_READ_TOOLS: &[&str] = &[
    "traverse",
    "hybrid_query",
    "find_similar",
    "get_node_at_time",
    "get_edge_at_time",
    "find_nodes_at_time",
    // Contradiction analysis (Issue #3352): `find_contradictions` runs an
    // O(entities * versions^2) scan and `contradiction_genealogy` an
    // O(versions^2) reconstruction — both potentially slow, so they enroll for
    // the uniform wall-clock-timeout + result-byte-cap coverage (Issue #3368).
    "contradiction_genealogy",
    "find_contradictions",
    // Semantic-search analysis tools (Issue #2907): read-only, potentially slow
    // graph+vector scans. They carry their own per-operation bounds, but enroll
    // here for the uniform wall-clock-timeout + result-byte-cap coverage every
    // other slow read gets (Issue #3368). At the default 30s timeout their
    // responses are unchanged.
    "semantic_path",
    "concept_analogy",
    "concept_mean",
    "find_duplicate_candidates",
    "semantic_horizon",
    "context_aspects",
];

/// Does this tool have its response governed by the per-query resource limits
/// (Issue #3368 residue)?
pub(crate) fn is_resource_limited_read_tool(name: &str) -> bool {
    RESOURCE_LIMITED_READ_TOOLS.contains(&name)
}

/// Read tools that honor the Issue #3348 provenance filter parameters
/// (`provenance_source`, `provenance_sources`, `min_confidence`,
/// `include_unattributed`). This is the single source of truth for schema
/// advertisement; each listed tool's handler parses the filter via
/// [`AletheiaMcpServer::parse_provenance_filter`].
pub(crate) const PROVENANCE_FILTERABLE_TOOLS: &[&str] = &[
    "get_node",
    "list_nodes",
    "get_outgoing_edges",
    "get_incoming_edges",
    "traverse",
    "find_similar",
    "hybrid_query",
];

/// Does this tool honor the provenance filter parameters (Issue #3348)?
pub(crate) fn is_provenance_filterable_tool(name: &str) -> bool {
    PROVENANCE_FILTERABLE_TOOLS.contains(&name)
}

fn make_input_schema<T: rmcp::schemars::JsonSchema>()
-> Arc<serde_json::Map<String, serde_json::Value>> {
    let schema = rmcp::schemars::schema_for!(T);
    let value = serde_json::to_value(schema).expect("JSON schema serialization should not fail");
    match value {
        serde_json::Value::Object(map) => Arc::new(map),
        _ => Arc::new(serde_json::Map::new()),
    }
}

/// Inject the snapshot-anchored cursor parameters (`use_cursor`, `cursor`) into
/// a generated tool `inputSchema` (Issue #3360).
///
/// The six cursorable read tools (`list_nodes`, `find_nodes_at_time`,
/// `get_outgoing_edges`, `get_incoming_edges`, `traverse`, `query`) read `use_cursor` /
/// `cursor` directly off the raw JSON arguments rather than through their typed
/// request structs, so those two parameters are absent from the derived schema
/// and would otherwise be undiscoverable to a client/LLM. This programmatically
/// adds them (both optional) to `inputSchema.properties` with clear
/// descriptions -- mirroring the sibling budget-param injection (#3353) rather
/// than threading the fields through every request-struct construction site.
fn inject_cursor_schema_params(
    schema: Arc<serde_json::Map<String, serde_json::Value>>,
) -> Arc<serde_json::Map<String, serde_json::Value>> {
    let mut map = (*schema).clone();
    let props = map
        .entry("properties")
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    if let Some(props) = props.as_object_mut() {
        props.insert(
            "use_cursor".to_string(),
            json!({
                "type": "boolean",
                "description": "Optional. Set true on the FIRST call to open a \
                    snapshot-anchored cursor scan; the response then carries an opaque \
                    `cursor` token to resume paging. Consistent, duplicate-free and \
                    gap-free under concurrent writes. Omit (or false) for the default \
                    offset pagination."
            }),
        );
        props.insert(
            "cursor".to_string(),
            json!({
                "type": "string",
                "description": "Optional. The opaque continuation token returned by a \
                    prior cursor page. Echo it back VERBATIM with no other arguments to \
                    fetch the next page. When the response omits `cursor` (has_more is \
                    false) the scan is complete."
            }),
        );
    }
    Arc::new(map)
}

/// [`make_input_schema`] for a cursorable read tool, with the `use_cursor` /
/// `cursor` parameters injected (see [`inject_cursor_schema_params`]).
fn make_cursor_input_schema<T: rmcp::schemars::JsonSchema>()
-> Arc<serde_json::Map<String, serde_json::Value>> {
    inject_cursor_schema_params(make_input_schema::<T>())
}

/// [`make_cursor_input_schema`] for a tool whose scan can be split, with the
/// `parallel` parameter.
fn make_scan_input_schema<T: rmcp::schemars::JsonSchema>()
-> Arc<serde_json::Map<String, serde_json::Value>> {
    let mut map = (*make_cursor_input_schema::<T>()).clone();
    if let Some(props) = map.get_mut("properties").and_then(|p| p.as_object_mut()) {
        props.insert(
            "parallel".to_string(),
            json!({
                "type": "integer",
                "minimum": 1,
                "maximum": parallel_cursor::MAX_PARALLEL_CURSORS,
                "description": "Optional. Split one large scan. Set it on the FIRST call to \
                    get up to this many cursors in `cursors` (and no rows). All of them read \
                    one snapshot, and together they return every row exactly once. Follow \
                    each one to its end like any `cursor`; they can be read at the same time."
            }),
        );
    }
    Arc::new(map)
}

// The read-only statement guard (`detect_mutating_clause`) moved to
// `crate::query::read_only` so the HTTP surface can reuse it for RBAC
// classification (Issue #3350). Re-imported here to keep call sites stable.
use crate::query::read_only::detect_mutating_clause;

/// Column metadata describing the structured shape of each `query` result row.
///
/// `QueryRow` does not carry the `RETURN` aliases, so the contract is the fixed
/// row schema rather than per-query projection names. Constructed once and
/// cloned cheaply on each call via `OnceLock`.
fn query_columns() -> serde_json::Value {
    use std::sync::OnceLock;
    static COLUMNS: OnceLock<serde_json::Value> = OnceLock::new();
    COLUMNS
        .get_or_init(|| {
            json!([
                {
                    "name": "entity",
                    "type": "node|edge",
                    "description": "The node or edge bound by the RETURN clause (with label and properties)."
                },
                {
                    "name": "score",
                    "type": "number|null",
                    "description": "Vector similarity score, present for ranked queries."
                },
                {
                    "name": "path",
                    "type": "array<{type:string,id:number}>|null",
                    "description": "Typed entity references along the traversal path (each element has `type` and `id`), when applicable."
                },
                {
                    "name": "timestamp",
                    "type": "string|null",
                    "description": "Bi-temporal point this row represents, when applicable."
                }
            ])
        })
        .clone()
}

/// Build the column schema for a computed/aggregate `query` result (#558).
///
/// When a result carries named `QueryRow::columns` (e.g. `RETURN count(*)` or
/// `RETURN n.dept, count(*)`), the response advertises those column names in
/// projection order instead of the static entity/score/path/timestamp schema,
/// so a caller can map each row's values to their columns.
fn computed_query_columns(names: &[String]) -> serde_json::Value {
    serde_json::Value::Array(
        names
            .iter()
            .map(|name| {
                json!({
                    "name": name,
                    "type": "value",
                    "description": "Computed column from a RETURN projection or aggregation."
                })
            })
            .collect(),
    )
}

/// Build the list of tool definitions advertised by this MCP server.
///
/// Shared between [`ServerHandler::list_tools`] and test helpers so the advertised tool
/// set and the `call_tool` dispatch table cannot silently drift apart.
pub(super) fn tool_definitions() -> Vec<Tool> {
    let mut tools = vec![
        Tool::new(
            "get_node",
            "Get a node by its ID. Returns the node's label and properties. \
                     Vector/embedding properties are elided by default (replaced with a \
                     `{type, dim, elided:true}` descriptor) to protect LLM context; pass \
                     `include_vectors: true` to receive the full float array.",
            make_input_schema::<GetNodeRequest>(),
        ),
        Tool::new(
            "create_node",
            "Create a new node with a label and optional properties. Optionally pass \
                     `valid_time` (ISO 8601 or microseconds since epoch) to record when this fact \
                     became true in the real world (backdating/future-dating); omit it to default \
                     to the transaction time. Transaction time is always system-assigned.",
            make_input_schema::<CreateNodeRequest>(),
        ),
        Tool::new(
            "update_node",
            "Update an existing node's properties. Send only the keys to change. Other keys \
                     keep their values. This tool cannot remove a key. Optionally pass \
                     `valid_time` (ISO 8601 or microseconds since epoch) to record when this update became true in the real \
                     world; omit it to default to the transaction time. Transaction time is always \
                     system-assigned.",
            make_input_schema::<UpdateNodeRequest>(),
        ),
        Tool::new(
            "delete_node",
            "Delete a node by its ID (safe-by-default). If the node has connected \
                     edges and `detach` is not true, the deletion is refused and the response \
                     reports `connected_edges`. Pass `detach: true` to delete the node together \
                     with all connected edges; the response then reports `edges_removed`. \
                     A delete withdraws the fact: later AS OF VALID_TIME reads do not find the \
                     node at any valid time. If the fact was true and then ended, use \
                     retract_node instead, so reads before the end still find it. \
                     Optional `valid_time` only dates the deletion record in the history; omit \
                     it to default to the transaction time. Not supported together with \
                     `detach: true` (cascade delete does not support backdating).",
            make_input_schema::<DeleteNodeRequest>(),
        ),
        Tool::new(
            "retract_node",
            "Retract a node as of a valid time (bi-temporal, safe-by-default): close its \
                     valid-time interval at `valid_time` (ISO 8601 or microseconds since epoch; \
                     defaults to now) WITHOUT deleting its history. Unlike delete_node, queries \
                     AS OF a valid time strictly before `valid_time` still return the node, and \
                     AS OF SYSTEM_TIME queries positioned before the retraction still show it \
                     open-ended. If the node has connected edges and `detach` is not true, the \
                     retraction is refused and the response reports `connected_edges`; pass \
                     `detach: true` to co-retract every connected edge at the same valid time \
                     (`edges_retracted` reports how many). Re-retracting is an idempotent no-op \
                     returning the existing interval with `already_retracted: true`. The response \
                     carries the closed half-open interval as `valid_from`/`valid_to` RFC 3339 \
                     strings. Transaction time is always system-assigned.",
            make_input_schema::<RetractNodeRequest>(),
        ),
        Tool::new(
            "retract_edge",
            "Retract an edge as of a valid time (bi-temporal): close its valid-time interval \
                     at `valid_time` (ISO 8601 or microseconds since epoch; defaults to now) \
                     WITHOUT deleting its history. Unlike delete_edge, queries AS OF a valid time \
                     strictly before `valid_time` still return the edge; AS OF SYSTEM_TIME queries positioned \
                     before the retraction still show it open-ended. Re-retracting is an \
                     idempotent no-op returning the existing interval with \
                     `already_retracted: true`. The response carries the closed half-open \
                     interval as `valid_from`/`valid_to` RFC 3339 strings. Transaction time is \
                     always system-assigned.",
            make_input_schema::<RetractEdgeRequest>(),
        ),
        Tool::new(
            "delete_node_cascade",
            "Delete a node and all its connected edges (cascade delete). \
                     This maintains referential integrity by removing orphaned edges.",
            make_input_schema::<DeleteNodeCascadeRequest>(),
        ),
        Tool::new(
            "list_nodes",
            "List nodes with optional label filter and pagination. The response carries \
                     `has_more` (true when more matching nodes exist beyond this page — always \
                     check it before trusting a count); when true, `next_offset` gives the \
                     `offset` to pass for the next page. `total_matching` is included when cheap \
                     (property-filtered queries) and omitted for plain label scans. \
                     Vector/embedding properties are elided by default (replaced with a \
                     `{type, dim, elided:true}` descriptor) to protect LLM context; pass \
                     `include_vectors: true` to receive the full float arrays. \
                     Pass `use_cursor: true` for snapshot-anchored cursor paging; echo the \
                     returned `cursor` back verbatim (no other args) for the next page; when \
                     the response omits `cursor` / `has_more` is false, the scan is complete. For a \
                     very large scan, pass `parallel: N` instead to get up to N `cursors` that \
                     can be read at the same time and together return every row once.",
            make_scan_input_schema::<ListNodesRequest>(),
        ),
        Tool::new(
            "count_nodes",
            "Count the total number of nodes.",
            make_input_schema::<CountNodesRequest>(),
        ),
        Tool::new(
            "get_edge",
            "Get an edge by its ID. Vector/embedding properties are elided by default \
                     (replaced with a `{type, dim, elided:true}` descriptor) to protect LLM \
                     context; pass `include_vectors: true` to receive the full float array.",
            make_input_schema::<GetEdgeRequest>(),
        ),
        Tool::new(
            "create_edge",
            "Create a new edge between two nodes. Optionally pass `valid_time` (ISO 8601 or \
                     microseconds since epoch) to record when this relationship became true in the \
                     real world (backdating/future-dating); omit it to default to the transaction \
                     time. Transaction time is always system-assigned.",
            make_input_schema::<CreateEdgeRequest>(),
        ),
        Tool::new(
            "update_edge",
            "Update an existing edge's properties. Send only the keys to change. Other keys \
                     keep their values. This tool cannot remove a key. Optionally pass \
                     `valid_time` (ISO 8601 or microseconds since epoch) to record when this update became true in the real \
                     world; omit it to default to the transaction time. Transaction time is always \
                     system-assigned.",
            make_input_schema::<UpdateEdgeRequest>(),
        ),
        Tool::new(
            "delete_edge",
            "Delete an edge by its ID. A delete withdraws the relationship: later AS OF \
                     VALID_TIME reads do not find the edge at any valid time. If the relationship \
                     was true and then ended, use retract_edge instead, so reads before the end \
                     still find it. Optional `valid_time` only dates the deletion record in the \
                     history; omit it to default to the transaction time.",
            make_input_schema::<DeleteEdgeRequest>(),
        ),
        Tool::new(
            "apply_batch",
            "Apply an ordered list of write operations ATOMICALLY (all-or-nothing) in one \
                     call. Each operation is a tagged object (`op`: create_node, create_edge, \
                     update_node, update_edge, delete_node, delete_edge) mirroring the single-op \
                     tools, including optional per-op `valid_time`. The delete ops withdraw a fact \
                     at every valid time; to end a fact that was true, call retract_node or \
                     retract_edge outside the batch. A `create_node` may carry a \
                     `ref` alias; later edge operations may reference batch-created nodes as \
                     '$alias' (or positionally as '$<index>') wherever a node id is accepted as \
                     an endpoint — forward references are rejected. If ANY operation fails \
                     (validation, unknown ref, constraint violation, detach refusal), NONE of \
                     the batch's writes take effect: atomicity holds for every acknowledged \
                     outcome and all non-crash failures. Recovery replays a batch whole or not \
                     at all; a WAL error that says 'durability status is UNKNOWN' can still \
                     replay as a whole batch (issues #3413, #3799). The error reports \
                     `details.failed_op_index`. `delete_node` honors the safe-by-default DETACH \
                     contract against committed AND batch-created edges. On success the response \
                     returns per-operation results in input order (ids and version ids for \
                     creates/updates) plus `ref_map` mapping every alias to its committed real \
                     id. Batch size is capped (default 1000; the limit is echoed on rejection). \
                     v1 limits: an op may not update/delete a node created in the same batch, \
                     and each committed entity accepts at most one write per batch.",
            make_input_schema::<ApplyBatchRequest>(),
        ),
        Tool::new(
            "list_edges",
            "List edges with optional label filter and pagination. Edges cannot be listed \
                     without a start node, so this returns guidance (use get_outgoing_edges / \
                     get_incoming_edges) with `has_more: false` for response-shape consistency. \
                     Vector/embedding properties are elided by default (replaced with a \
                     `{type, dim, elided:true}` descriptor) to protect LLM context; pass \
                     `include_vectors: true` to receive the full float arrays.",
            make_input_schema::<ListEdgesRequest>(),
        ),
        Tool::new(
            "count_edges",
            "Count the total number of edges.",
            make_input_schema::<CountEdgesRequest>(),
        ),
        Tool::new(
            "get_outgoing_edges",
            "Get all outgoing edges from a node. Returns the complete set (never \
                     truncated) in the default full-adjacency mode, so the response carries \
                     `has_more: false` and `total_matching` equal to `count`; with \
                     `use_cursor: true` the adjacency is paged and `has_more` may be true with a \
                     continuation `cursor`. Vector/embedding properties are elided \
                     by default (replaced with a `{type, dim, elided:true}` descriptor) to \
                     protect LLM context; pass `include_vectors: true` to receive the full float \
                     arrays. Pass `use_cursor: true` for snapshot-anchored cursor paging; echo \
                     the returned `cursor` back verbatim (no other args) for the next page; when \
                     the response omits `cursor` / `has_more` is false, the scan is complete.",
            make_cursor_input_schema::<GetOutgoingEdgesRequest>(),
        ),
        Tool::new(
            "get_incoming_edges",
            "Get all incoming edges to a node. Returns the complete set (never truncated) \
                     in the default full-adjacency mode, so the response carries \
                     `has_more: false` and `total_matching` equal to `count`; with \
                     `use_cursor: true` the adjacency is paged and `has_more` may be true with a \
                     continuation `cursor`. Vector/embedding properties are elided by \
                     default (replaced with a `{type, dim, elided:true}` descriptor) to protect \
                     LLM context; pass `include_vectors: true` to receive the full float arrays. \
                     Pass `use_cursor: true` for snapshot-anchored cursor paging; echo the \
                     returned `cursor` back verbatim (no other args) for the next page; when the \
                     response omits `cursor` / `has_more` is false, the scan is complete.",
            make_cursor_input_schema::<GetIncomingEdgesRequest>(),
        ),
        Tool::new(
            "traverse",
            "Traverse the graph starting from a node. The response carries `has_more` \
                     (true when the traversal was truncated by `limit` — check it before trusting \
                     `count`); when true, `next_offset` gives the `offset` to pass for the next \
                     page. Vector/embedding properties are \
                     elided by default (replaced with a `{type, dim, elided:true}` descriptor) to \
                     protect LLM context; pass `include_vectors: true` to receive the full float \
                     arrays. Accepts optional as_of_valid_time / as_of_transaction_time (ISO 8601 \
                     or microseconds since epoch) to walk the graph as it existed at that \
                     bi-temporal instant instead of the current state -- e.g. \"Alice's KNOWS \
                     network as of last year\". Edges/nodes not valid at that instant are \
                     excluded; omitting both parameters reproduces today's current-state behavior \
                     exactly. Pass `use_cursor: true` for snapshot-anchored cursor paging; echo \
                     the returned `cursor` back verbatim (no other args) for the next page; when \
                     the response omits `cursor` / `has_more` is false, the scan is complete.",
            make_cursor_input_schema::<TraverseRequest>(),
        ),
        Tool::new(
            "find_similar",
            "Find nodes similar to a query embedding. The response carries `has_more` \
                     (true when more similar nodes exist beyond the returned `k`); when true, \
                     `next_offset` gives the `offset` to pass for the next page. Pagination via \
                     `offset` only reaches the top-ranked matches up to the server's k cap \
                     (`offset + k` bounded); querying past that horizon returns an empty page with \
                     `has_more: false` rather than an unbounded search. The similarity \
                     `score` is always returned in full. Vector/embedding properties on the \
                     returned nodes are elided by default (replaced with a \
                     `{type, dim, elided:true}` descriptor) to protect LLM context; pass \
                     `include_vectors: true` to receive the full float arrays.",
            make_input_schema::<FindSimilarRequest>(),
        ),
        Tool::new(
            "embed_query",
            "Generate a single dense embedding vector from a text string using the server's \
                     configured embedding model (Issue #2906). Returns `{embedding, dim}`. Use it \
                     to build a query vector for find_similar, or as a general text-to-vector \
                     utility. Requires the server to be built with the `embeddings` feature and to \
                     have a model configured; otherwise returns a structured \
                     FAILED_PRECONDITION error. Input size is bounded.",
            make_input_schema::<EmbedQueryRequest>(),
        ),
        Tool::new(
            "embed_text",
            "Generate dense embeddings for multiple texts with real chunk expansion (Issue \
                     #2906): each input document is split into contiguous character windows and \
                     every chunk is embedded independently, so a long document yields MULTIPLE \
                     embeddings instead of one truncated vector. Returns per-chunk results \
                     `{text, metadata, embedding, dim}` aligned to their source chunk via the \
                     model's own chunk output (never a positional zip); `metadata` carries the \
                     originating `source_index` and `chunk_index`. An optional `max_chunks` caps \
                     the returned embeddings (a value of 0 is rejected as INVALID_ARGUMENT); the \
                     response sets `truncated: true` when the cap trims the expansion. Requires \
                     the `embeddings` feature and a configured model; otherwise returns a \
                     structured FAILED_PRECONDITION error. Input count and size are bounded.",
            make_input_schema::<EmbedTextRequest>(),
        ),
        Tool::new(
            "semantic_search",
            "Text semantic search (Issue #2906): embed `query_text` with the server's \
                     configured model, then run the exact find_similar k-NN path against the vector \
                     index on `property_name`, so the response envelope is identical to \
                     find_similar (results, score, temporal block, #3220 vector elision, #3226 \
                     pagination). Refuses with FAILED_PRECONDITION if the index/property does not \
                     exist, INVALID_ARGUMENT on an embedding-dimension mismatch. Requires the \
                     `embeddings` feature and a configured model.",
            make_input_schema::<SemanticSearchRequest>(),
        ),
        Tool::new(
            "create_node_with_embedding",
            "Create a node whose embedding is generated from `text` (Issue #2906): embed the \
                     text with the server's configured model and store the vector under \
                     `embedding_property` (alongside any other `properties`), compatible with \
                     enable_vector_index / find_similar / semantic_search. Supports optional \
                     `valid_time` and `provenance`. Requires the `embeddings` feature and a \
                     configured model.",
            make_input_schema::<CreateNodeWithEmbeddingRequest>(),
        ),
        Tool::new(
            "update_node_embedding",
            "Regenerate a node's embedding from `text` and update ONLY the embedding property \
                     (Issue #2906). It reads the node and MERGES its existing properties. Then it \
                     overrides `embedding_property` with the new vector. Every other \
                     property is preserved. \
                     Supports optional `valid_time`. Requires the `embeddings` feature and a \
                     configured model.",
            make_input_schema::<UpdateNodeEmbeddingRequest>(),
        ),
        Tool::new(
            "enable_vector_index",
            "Enable vector indexing on a property.",
            make_input_schema::<EnableVectorIndexRequest>(),
        ),
        Tool::new(
            "list_vector_indexes",
            "List all enabled vector indexes.",
            make_input_schema::<ListVectorIndexesRequest>(),
        ),
        Tool::new(
            "enable_property_index",
            "Enable an index on a node label+property pair, so queries that filter on it stop \
                     scanning every node of the label. `kind` 'equality' (default) answers =; \
                     'ordered' also answers <, <=, >, >=, STARTS WITH and ORDER BY ... LIMIT. \
                     Reads of the current state only: AS OF queries do not use it. Kept across \
                     restarts. Does nothing if the pair has such an index already.",
            make_input_schema::<EnablePropertyIndexRequest>(),
        ),
        Tool::new(
            "drop_property_index",
            "Drop the property index of a label+property pair. No data is lost: queries scan \
                     again. FAILED_PRECONDITION if the pair has no index.",
            make_input_schema::<DropPropertyIndexRequest>(),
        ),
        Tool::new(
            "list_property_indexes",
            "List all property indexes with label, property and kind ('equality' or 'ordered').",
            make_input_schema::<ListPropertyIndexesRequest>(),
        ),
        Tool::new(
            "enable_unique_constraint",
            "Enable a uniqueness constraint on a label+property pair. Fails fast if existing duplicates are found.",
            make_input_schema::<EnableUniqueConstraintRequest>(),
        ),
        Tool::new(
            "list_unique_constraints",
            "List all active uniqueness constraints.",
            make_input_schema::<ListUniqueConstraintsRequest>(),
        ),
        Tool::new(
            "get_node_at_time",
            "Get node state at a specific time.",
            make_input_schema::<GetNodeAtTimeRequest>(),
        ),
        Tool::new(
            "get_edge_at_time",
            "Get edge state at a specific time.",
            make_input_schema::<GetEdgeAtTimeRequest>(),
        ),
        Tool::new(
            "find_nodes_at_time",
            "Find nodes by label (and optional exact property_key/property_value match) as of \
                     a bi-temporal point -- resolve e.g. \"the Person named Alice as of \
                     2024-01-01\" in one call, without knowing any node ID. `valid_time` is \
                     required (ISO 8601 or microseconds since epoch); `transaction_time` is \
                     optional and defaults to now. Each returned node is reconstructed AS IT \
                     EXISTED at that coordinate (not its current state); nodes that did not \
                     exist, or whose property value did not hold, at that point are excluded. \
                     Recalling a since-deleted node requires anchoring BOTH dimensions before \
                     the deletion. Results are sorted by node id; the response echoes the \
                     resolved valid_time/transaction_time and carries `has_more`/`next_offset`/\
                     `total_matching` pagination metadata. On databases with very large \
                     bi-temporal history the candidate scan is capped; the response then sets \
                     `sampled: true` and `total_matching` counts matches within the sampled \
                     candidate set only. Vector/embedding properties are \
                     elided by default; pass `include_vectors: true` for full arrays. \
                     Pass `use_cursor: true` for snapshot-anchored cursor paging; echo the \
                     returned `cursor` back verbatim (no other args) for the next page; when the \
                     response omits `cursor` / `has_more` is false, the scan is complete. For a \
                     very large scan, pass `parallel: N` instead to get up to N `cursors` that \
                     can be read at the same time and together return every row once.",
            make_scan_input_schema::<FindNodesAtTimeRequest>(),
        ),
        Tool::new(
            "list_changes",
            "List graph-wide changes (node & edge versions) committed in a transaction-time window, with optional valid-time and label filters and stable cursor pagination. Discover what changed without knowing entity IDs.",
            make_input_schema::<ListChangesRequest>(),
        ),
        Tool::new(
            "await_changes",
            "Long-poll for the next committed changes matching an optional node-label / edge-type / change-type filter. Blocks up to timeout_ms (default 25000, max 60000); resume losslessly by passing the prior resume_token back as from_token. The streaming counterpart to list_changes.",
            make_input_schema::<AwaitChangesRequest>(),
        ),
        Tool::new(
            "get_node_at_valid_time",
            "Get node state at a specific valid time (independent dimension query).",
            make_input_schema::<GetNodeAtValidTimeRequest>(),
        ),
        Tool::new(
            "get_node_at_transaction_time",
            "Get node state at a specific transaction time (independent dimension query).",
            make_input_schema::<GetNodeAtTransactionTimeRequest>(),
        ),
        Tool::new(
            "get_node_history",
            "Get complete version history of a node.",
            make_input_schema::<GetNodeHistoryRequest>(),
        ),
        Tool::new(
            "diff_node_versions",
            "Compute the difference between two versions of a node.",
            make_input_schema::<DiffNodeVersionsRequest>(),
        ),
        Tool::new(
            "get_edge_at_valid_time",
            "Get edge state at a specific valid time (independent dimension query).",
            make_input_schema::<GetEdgeAtValidTimeRequest>(),
        ),
        Tool::new(
            "get_edge_at_transaction_time",
            "Get edge state at a specific transaction time (independent dimension query).",
            make_input_schema::<GetEdgeAtTransactionTimeRequest>(),
        ),
        Tool::new(
            "get_edge_history",
            "Get complete version history of an edge.",
            make_input_schema::<GetEdgeHistoryRequest>(),
        ),
        Tool::new(
            "diff_edge_versions",
            "Compute the difference between two versions of an edge.",
            make_input_schema::<DiffEdgeVersionsRequest>(),
        ),
        Tool::new(
            "get_belief_revisions",
            "Audit when and why the database changed its mind about a node or edge \
             (Issue #3362): classify each stored version transition as \
             initial_assertion / correction / world_change / retraction / reaffirmation, \
             with the provenance and confidence trajectory. Optionally scope to one \
             property key or a transaction-time coordinate. Requires the \
             `semantic-temporal` feature.",
            make_input_schema::<GetBeliefRevisionsRequest>(),
        ),
        Tool::new(
            "create_drift_monitor",
            "Declare a semantic-drift monitor (Issue #3367): watch a vector \
             property and fire a durable, queryable alarm when meaning drifts \
             past a threshold over a time window (per-entity or label-centroid; \
             on-write or scheduled). Requires the `semantic-temporal` feature.",
            make_input_schema::<CreateDriftMonitorRequest>(),
        ),
        Tool::new(
            "list_drift_monitors",
            "List all declared drift monitors and their specs (Issue #3367). \
             Requires the `semantic-temporal` feature.",
            make_input_schema::<ListDriftMonitorsRequest>(),
        ),
        Tool::new(
            "delete_drift_monitor",
            "Delete a drift monitor by id, removing it from future evaluation \
             (Issue #3367). Requires the `semantic-temporal` feature.",
            make_input_schema::<DeleteDriftMonitorRequest>(),
        ),
        Tool::new(
            "query_drift_alarms",
            "Query fired drift alarms (Issue #3367), filtered by monitor, label, \
             resolved state, and fire-time window. Each alarm carries the measured \
             distance, threshold, metric, both compared coordinates, and version \
             refs. Requires the `semantic-temporal` feature.",
            make_input_schema::<QueryDriftAlarmsRequest>(),
        ),
        Tool::new(
            "resolve_drift_alarm",
            "Resolve a drift alarm (Issue #3367) as a recorded, AS OF-stable \
             update (the alarm is never deleted). Requires the `semantic-temporal` \
             feature.",
            make_input_schema::<ResolveDriftAlarmRequest>(),
        ),
        Tool::new(
            "contradiction_genealogy",
            "Reconstruct how conflicting claims about one fact evolved across \
             bi-temporal history and provenance (Issue #3352): every competing \
             claim's valid/transaction intervals, provenance, supersession chain, \
             the divergence point, per-source trust summary, and a prose narrative. \
             Requires the `semantic-temporal` feature.",
            make_input_schema::<ContradictionGenealogyRequest>(),
        ),
        Tool::new(
            "find_contradictions",
            "Scan the database (by label / property / time window, paginated) for \
             entity+property pairs holding conflicting values over overlapping \
             valid-time intervals (Issue #3352). Requires the `semantic-temporal` \
             feature.",
            make_input_schema::<FindContradictionsRequest>(),
        ),
        Tool::new(
            "counterfactual_replay",
            "Materialize a read-only counterfactual view that excludes a source's \
             writes and report the blast radius — which entities changed or were \
             removed (Issue #3357). The real database is never mutated; the \
             response carries a `counterfactual: true` marker. Requires the \
             `semantic-temporal` feature.",
            make_input_schema::<CounterfactualReplayRequest>(),
        ),
        Tool::new(
            "trust_breakdown",
            "Explain a fact's computed confidence as a tree over its derivation \
             lineage (Issue #3382): each node's version-pinned reference, status, \
             computed confidence, classification, and combinator. Requires the \
             `semantic-reasoning` feature.",
            make_input_schema::<TrustBreakdownRequest>(),
        ),
        Tool::new(
            "list_trust_policies",
            "List the active trust-propagation policies (Issue #3382): the \
             database default combinator + missing-confidence rule and per-label \
             overrides. Requires the `semantic-reasoning` feature.",
            make_input_schema::<ListTrustPoliciesRequest>(),
        ),
        Tool::new(
            "hybrid_query",
            "Execute a hybrid query combining graph traversal, vector similarity, and \
                     temporal filtering. Every argument applies to every combination: the \
                     candidates (a start node or its traversal, else the whole graph) are read as \
                     of `valid_time`/`transaction_time`, filtered by `filter_label`, ranked by \
                     `query_embedding`, and cut to `top_k` and `limit`. An argument with no effect \
                     is refused with INVALID_ARGUMENT. The `similarity_score` is always returned in full. \
                     Vector/embedding properties on returned nodes are elided by default \
                     (replaced with a `{type, dim, elided:true}` descriptor) to protect LLM \
                     context; pass `include_vectors: true` to receive the full float arrays.",
            make_input_schema::<HybridQueryRequest>(),
        ),
        Tool::new(
            "query",
            "Execute a single READ-ONLY declarative query and get structured rows back, \
             replacing a chain of get_node/traverse/filter calls. \
             `language` is \"cypher\" or \"aql\"; pass the statement in `query` and optional \
             `$param` bindings in `params` (Cypher only; numeric arrays are treated as \
             embeddings). \
             Supported read-only subset: MATCH patterns with node/edge labels and inline \
             property filters, variable-depth traversal (-[:REL*1..3]->), directions \
             (->, <-, -), WHERE, RETURN [DISTINCT] / AS aliases, ORDER BY, SKIP/LIMIT, WITH \
             chaining, vector similarity ranking, and bi-temporal scoping \
             (AS OF TIMESTAMP/VALID_TIME/SYSTEM_TIME, FOR SYSTEM_TIME AS OF, BETWEEN ... AND ...). \
             AQL WHERE clauses can filter on write-time provenance (Issue #3354a) via the \
             read-only accessors source(x)/confidence(x)/reason(x) (e.g. \
             WHERE confidence(n) >= 0.9 AND source(n) = 'hr-system') and provenance(x) IS [NOT] NULL; \
             provenance is evaluated on the version visible at the query's AS OF coordinate, \
             unattributed versions are excluded (select them with provenance(x) IS NULL). \
             Mutating statements (CREATE/MERGE/SET/DELETE/REMOVE/DETACH/DROP/CALL/FOREACH/LOAD) \
             are rejected before execution and never write. Results are capped (default 100, \
             max 10000 rows; `truncated` indicates a cap hit). Per-query resource limits \
             (Issue #3368) bound each call: a wall-clock timeout, a result-row cap (disclosed \
             via `truncated`), and a result-byte cap. Pass optional `limits` \
             ({timeout_ms, max_result_rows, max_response_bytes}) to tighten within the operator \
             ceilings; a timeout or byte-cap breach fails closed with a RESOURCE_EXHAUSTED \
             error (timeouts are retriable, byte-cap breaches are not), and an over-ceiling \
             override is rejected INVALID_ARGUMENT. Errors are returned as a \
             structured {error:{kind,code,retriable,message,clause?,language,details?}} payload \
             (kinds: invalid_request, read_only_violation, language_unavailable, parse_error, \
             unsupported_construct, invalid_params, runtime_error; code/retriable follow the \
             uniform MCP error contract) so callers can self-correct. \
             To read a result larger than the row cap, set use_cursor: true and pass the \
             returned `cursor` back alone for each next page; `limit` is the page size. All \
             pages read one snapshot. ORDER BY, DISTINCT, aggregates, vector ranking and \
             BETWEEN cannot be paged and return unsupported_construct. For a very large result, \
             pass parallel: N to get up to N `cursors` that can be read at the same time and \
             together return every row once (not with SKIP or LIMIT).",
            make_scan_input_schema::<QueryRequest>(),
        ),
        Tool::new(
            "get_schema",
            "Discover the graph's schema: distinct node labels and edge/relationship types, \
             each with an entity count and the union of property keys observed. Call this \
             first to learn what labels/edge-types/properties exist before guessing names in \
             list_nodes, traverse, or query. Accepts optional as_of_valid_time / \
             as_of_transaction_time (ISO 8601 or microseconds since epoch) to return the \
             schema as it existed at that bi-temporal instant instead of the current state. \
             Returns a well-formed empty summary on an empty database, never an error.",
            make_input_schema::<GetSchemaRequest>(),
        ),
        Tool::new(
            "temporal_extent",
            "Report the dataset's queryable bi-temporal extent: valid_time {earliest, latest} \
             and transaction_time {earliest, latest} as RFC3339 strings, in one call. Call \
             this BEFORE issuing AS OF queries so the target instant lands inside recorded \
             data — an AS OF before valid_time.earliest returns empty results that are \
             otherwise indistinguishable from 'the fact never existed'. Bounds cover ALL \
             recorded history, including expired/superseded versions and deletions (a 2019 \
             fact later corrected still counts toward earliest); this is a calendar RANGE, \
             not a current-state count. Convention: earliest = the minimum interval start in \
             that dimension; latest = the maximum of interval starts and CLOSED interval \
             ends. Open-ended intervals (still-valid facts / still-current records) \
             contribute only their start, so latest is the newest finite recorded event \
             coordinate, never +infinity. An empty database returns explicit nulls for every \
             bound, never 0/epoch-1970. Bounds only ever widen while the server runs, so \
             callers can cache the result for a session. Bounds span all \
             recorded history, in memory and in cold storage. Pass by_label: true \
             to also receive the same bounds per node label (node_labels) and per edge type \
             (edge_types); this reads the versions in cold storage too, so it is slower with much \
             history there.",
            make_input_schema::<TemporalExtentRequest>(),
        ),
        Tool::new(
            "lineage_upstream",
            "Query the UPSTREAM derivation lineage of a fact (Issue #3371): 'what was this fact \
             derived from?', transitively — the evidence chain for citation-grade answers. \
             Arguments: entity_kind ('node'|'edge'), id, version (lineage is version-pinned; use \
             the exact version whose evidence you want), optional max_depth (transitive hop cap; \
             1 = direct parents), optional limit (default 100) and offset for pagination, and \
             optional as_of_transaction_time (ISO 8601 / RFC 3339 or integer microseconds) to see \
             lineage as it was recorded by that transaction time. Returns {direction:'upstream', \
             root, entries[], count, has_more, next_offset?}; each entry is a version-pinned ref \
             {entity_kind, id, version} plus depth (min hops from the root) and status \
             ('current'|'superseded'|'absent'). Lineage records are immutable, so a source that \
             was later retracted/deleted still resolves and is marked 'absent'. Declare lineage at \
             write time via the create_node/create_edge/update_node/update_edge `derived_from` \
             parameter.",
            make_input_schema::<LineageQueryRequest>(),
        ),
        Tool::new(
            "lineage_downstream",
            "Query the DOWNSTREAM derivation lineage of a fact (Issue #3371): 'what has been \
             derived from this fact?', transitively — the retraction BLAST RADIUS. When an input \
             fact is found wrong or retracted, one call enumerates every transitively derived \
             fact so you can assess contamination. Arguments: entity_kind ('node'|'edge'), id, \
             version, optional max_depth (transitive hop cap; 1 = direct children), optional limit \
             (default 100) and offset for pagination, and optional as_of_transaction_time (ISO \
             8601 / RFC 3339 or integer microseconds). Returns {direction:'downstream', root, \
             entries[], count, has_more, next_offset?}; each entry is a version-pinned ref \
             {entity_kind, id, version} plus depth (min hops from the root) and status \
             ('current'|'superseded'|'absent'). Version-pinned: the closure reflects exactly the \
             versions that declared this fact as a source.",
            make_input_schema::<LineageQueryRequest>(),
        ),
        Tool::new(
            "audit_export",
            "Produce a SIGNED, self-contained audit export of a single entity's (node or edge) \
             complete bi-temporal history plus provenance — a portable evidence artifact a \
             third party can verify OFFLINE with only the signer's public key (no database, no \
             network). Use this to answer 'prove what the system knew about entity X, and \
             when' for compliance, audits, GDPR/CCPA subject-access requests, or legal \
             discovery. Arguments: entity_type ('node'|'edge'), entity_id, optional \
             database_id (recorded in the artifact), optional redact_keys (property keys whose \
             VALUES are omitted while the redaction stays recorded and verifiable). The \
             artifact contains every version across both time dimensions (including superseded \
             versions and delete tombstones), per-version provenance/principal where recorded, \
             a per-version hash chain (SHA-256 under the default crypto profile, SHA-384 \
             under cnsa2), and a signature over the chain root: ed25519+ml-dsa-87 under the \
             default crypto profile, ml-dsa-87 under cnsa2. \
             The signing key is operator-provided out of band via the \
             ALETHEIADB_AUDIT_SIGNING_KEY environment variable (32-byte hex seed); the secret \
             is never returned — only the public key travels in the artifact. Returns the \
             artifact JSON plus public_key, signature_scheme, hash_algorithm, chain_root, and \
             entity/version \
             counts. Note: \
             delete/retract operations do not yet stamp an authenticated principal (#3427); \
             the export surfaces provenance faithfully, including its absence, and never \
             fabricates attribution.",
            make_input_schema::<AuditExportRequest>(),
        ),
        Tool::new(
            "database_stats",
            "Get a holistic database statistics snapshot in one call (no arguments). Use it \
             to orient yourself before querying: how big is the dataset, how much history \
             exists to time-travel through, where that history lives, and what durability \
             is active. Returns: `current` {node_count, edge_count} (current-state graph \
             size); `historical` {total_node_versions, total_edge_versions, unique_nodes, \
             unique_edges, anchor_count, delta_count, node/edge anchor+delta breakdowns, \
             compression_ratio} (bi-temporal depth of the in-RAM store; anchors are full \
             snapshots, deltas are changes — anchor_count + delta_count always equals total \
             versions, and compression_ratio = anchors/total, lower is better); \
             `cold_storage` — `{enabled: false}` when no cold (disk) tier is configured \
             (this means NOT CONFIGURED, never '0 cold versions'), or `{enabled: true, \
             node_versions_stored, edge_versions_stored, compression_ratio, tier_access: \
             {hot_hits, warm_hits, cold_hits, misses}}` showing how many versions live on \
             disk (counts persist across restarts) and how reads distribute across the \
             hot/warm-cache/cold tiers (compression_ratio and tier_access count activity \
             since the current process opened the database); `wal` {enabled, \
             durability_mode (synchronous|async|group_commit|async_batched), current_lsn \
             (the NEXT log sequence number to be allocated), total_appends, healthy}. All \
             values are O(1)/cached counter reads — this call never scans versions and is \
             safe to call frequently. Counts only, point-in-time: for the calendar RANGE \
             of stored history (earliest/latest timestamps) use temporal_extent; \
             for per-label breakdowns use get_schema.",
            make_input_schema::<DatabaseStatsRequest>(),
        ),
        // ── Semantic-search analysis tools (Issue #2907) ──────────────────
        Tool::new(
            "semantic_path",
            "Find a path between two nodes guided by vector similarity (A* over the \
             `semantic-search` cohort's Semantic Navigator). Returns the node-id path plus its \
             length. Requires a vector index on `property_name`; both endpoints must carry that \
             embedding. The search is bounded (a node-expansion budget derived from `max_depth`, \
             clamped to 20) so it is safe on large graphs. Requires the `semantic-search` \
             feature; otherwise returns a FAILED_PRECONDITION.",
            make_input_schema::<SemanticPathRequest>(),
        ),
        Tool::new(
            "concept_analogy",
            "Solve a vector analogy `a : b :: c : ?` over node embeddings (Concept Algebra): \
             returns the top-k nodes nearest `b - a + c`, each with a similarity score. Requires \
             a vector index on `property_name`. Requires the `semantic-search` feature; otherwise \
             returns a FAILED_PRECONDITION.",
            make_input_schema::<ConceptAnalogyRequest>(),
        ),
        Tool::new(
            "concept_mean",
            "Rank the top-k nodes nearest the centroid (mean embedding) of a set of nodes \
             (Concept Algebra). Useful for 'find things like this whole group'. Requires a vector \
             index on `property_name`; the node set is capped. Requires the `semantic-search` \
             feature; otherwise returns a FAILED_PRECONDITION.",
            make_input_schema::<ConceptMeanRequest>(),
        ),
        Tool::new(
            "find_duplicate_candidates",
            "Find near-duplicate candidates for a node by embedding similarity (Highlander \
             entity-resolution detector): returns candidates at or above `threshold`, each with a \
             similarity score. The search compares the embeddings stored under \
             `property_name`, which must have a vector index. Requires the `semantic-search` \
             feature; otherwise returns a FAILED_PRECONDITION.",
            make_input_schema::<FindDuplicateCandidatesRequest>(),
        ),
        Tool::new(
            "semantic_horizon",
            "Map a node's semantic event horizon (Horizon engine): starting from `seed`, expand \
             through neighbours whose similarity is at or above `threshold` (the interior); the \
             first neighbours to fall below form the horizon (boundary). Returns sorted interior \
             and horizon node-id sets with counts. `threshold` must be in [0, 1]; `max_depth` is \
             clamped to 20. Requires a vector index on `property_name` and the `semantic-search` \
             feature; otherwise returns a FAILED_PRECONDITION.",
            make_input_schema::<SemanticHorizonRequest>(),
        ),
        Tool::new(
            "context_aspects",
            "Decompose a node's neighbourhood into distinct semantic aspects (Chameleon): each \
             aspect carries a weight, representative exemplar node ids, and a centroid vector \
             (elided by default per #3220 — pass `include_vectors: true` for the full array). \
             Useful for disentangling multi-faceted context. Requires a vector index on \
             `property_name` and the `semantic-search` feature; otherwise returns a \
             FAILED_PRECONDITION.",
            make_input_schema::<ContextAspectsRequest>(),
        ),
        Tool::new(
            "verify_chain",
            "Verify the tamper-evident provenance hash chain (Issue #3351) — proof that the \
             recorded bi-temporal history has not been altered. Three modes: (1) FULL (no \
             arguments) walks the whole chain from genesis and, on tamper, reports the \
             `earliest_broken_seq`; (2) ENTITY-SCOPED (pass `entity_kind` 'node'|'edge' and \
             `id`) recomputes only that entity's contribution; (3) ANCHOR EXTENSION (pass \
             `against`, a previously exported chain head from export_chain_head) proves the \
             current chain append-only-extends that anchor, detecting rollback (truncation) \
             and fork (divergence). Read-only. Returns {scope, passed, head_seq, head_digest, \
             earliest_broken_seq, reason, transactions_checked}. Requires the chain to be \
             enabled for this database; if it is not, returns a FAILED_PRECONDITION error \
             (never a silent empty pass).",
            make_input_schema::<VerifyChainRequest>(),
        ),
        Tool::new(
            "export_chain_head",
            "Export the current provenance hash chain head as an external anchor (Issue \
             #3351). Store the returned checkpoint offsite; later pass it back as \
             verify_chain's `against` argument to prove the chain has only been appended to \
             (detecting rollback and fork). No arguments. Returns the chain head {seq, digest, \
             commit_ts, anchor_lsn, genesis_digest} with digests as lowercase hex. Requires \
             the chain to be enabled; otherwise returns a FAILED_PRECONDITION error.",
            make_input_schema::<ExportChainHeadRequest>(),
        ),
        // Namespace management (Issue #3349, PR3b).
        Tool::new(
            "create_namespace",
            "Create (register) an agent-scoped namespace so it is listable/describable even \
             when empty (Issue #3349). Pass `name` (e.g. 'agent:planner'; charset \
             [A-Za-z0-9._:/-], max 128 bytes) and an optional `description`. Returns the created \
             namespace {name, description, created_at}. A duplicate name (or the implicit \
             'default') is a CONFLICT; a malformed name or the reserved 'all' selector is \
             INVALID_ARGUMENT. Registering up front is optional — writing to an unknown namespace \
             auto-registers it — but doing so lets you record a description and detect typos via \
             list_namespaces.",
            make_input_schema::<CreateNamespaceRequest>(),
        ),
        Tool::new(
            "list_namespaces",
            "List all registered namespaces (the implicit 'default' first, then others in \
             creation order), so a caller can discover every scope and catch a mistyped \
             auto-registered namespace (Issue #3349). No arguments. Returns \
             {namespaces:[{name, description, created_at, node_count, edge_count}], count}; the \
             per-namespace current-state node/edge counts are O(1) membership-index reads.",
            make_input_schema::<ListNamespacesRequest>(),
        ),
        Tool::new(
            "describe_namespace",
            "Describe a single namespace by name (Issue #3349). Pass `name`; returns \
             {name, description, created_at, node_count, edge_count}. The implicit 'default' \
             namespace always resolves; an unregistered name returns NOT_FOUND with \
             details.namespace.",
            make_input_schema::<DescribeNamespaceRequest>(),
        ),
        // GDPR crypto-shred — ADMIN-class (Issue #3359, Slice 4b). The first
        // Admin-class MCP tools.
        Tool::new(
            "designate_subject",
            "ADMIN. Designate a GDPR erasure subject over one or more targets — whole \
             nodes/edges and/or specific property keys (Issue #3359). Pass `subject_id` \
             (non-empty, <=256 bytes, no control chars) and a non-empty `targets` array of \
             {entity_kind:'node'|'edge', id, keys?} — `keys` present seals only those \
             properties, absent/empty seals the whole entity. Designating an already-active \
             subject merges the new targets in. Requires encryption configured, else \
             FAILED_PRECONDITION. Erasure of the designated subject later renders its sealed \
             payload permanently undecryptable.",
            make_input_schema::<DesignateSubjectRequest>(),
        ),
        Tool::new(
            "erase_subject",
            "ADMIN. Irreversibly erase a designated GDPR subject: destroy its key material so \
             its sealed payload becomes permanently undecryptable, and return a signed erasure \
             attestation {subject_id, entity_count, timestamp, timestamp_micros, signature (hex), \
             signature_scheme, signer_public_key (hex)} — never any property content or key material. Pass \
             `subject_id`. Erasing an undesignated subject is FAILED_PRECONDITION; re-erasing is \
             an idempotent no-op returning the recorded attestation.",
            make_input_schema::<EraseSubjectRequest>(),
        ),
    ];

    // Advertise the Issue #3353 token budget on every budgetable read tool by
    // (a) injecting the three budget parameters into its generated
    // `inputSchema.properties` so they are machine-discoverable, and (b)
    // appending a uniform prose hint to its description as a secondary,
    // human-readable pointer. Both are kept in lockstep with
    // `BUDGETABLE_READ_TOOLS` (the dispatch-path source of truth) without
    // editing each tool literal.
    for tool in tools.iter_mut() {
        if is_budgetable_read_tool(&tool.name) {
            inject_budget_schema_params(&mut tool.input_schema);
            let mut desc = tool.description.as_deref().unwrap_or("").to_string();
            desc.push_str(BUDGET_TOOL_HINT);
            tool.description = Some(std::borrow::Cow::Owned(desc));
        }
        // Advertise the Issue #3348 provenance filter on every filterable read
        // tool, kept in lockstep with `PROVENANCE_FILTERABLE_TOOLS`.
        if is_provenance_filterable_tool(&tool.name) {
            inject_provenance_filter_schema_params(&mut tool.input_schema);
            let mut desc = tool.description.as_deref().unwrap_or("").to_string();
            desc.push_str(PROVENANCE_FILTER_TOOL_HINT);
            if takes_as_of(tool) {
                desc.push_str(" The filter composes with `as_of_*`.");
            } else {
                desc.push_str(" This tool takes no `as_of_*` argument. ");
                desc.push_str(as_of_guard::past_state_hint(&tool.name).0);
            }
            tool.description = Some(std::borrow::Cow::Owned(desc));
        }
        // Advertise the Issue #3372 provenance-weighted fusion policy on
        // `find_similar` / `hybrid_query`, only when the feature is compiled
        // (so an unusable param is never advertised). Count-neutral: adds a
        // param, not a tool.
        #[cfg(feature = "semantic-retrieval-fusion")]
        if is_fusion_policy_tool(&tool.name) {
            inject_fusion_policy_schema_params(&mut tool.input_schema);
            let mut desc = tool.description.as_deref().unwrap_or("").to_string();
            desc.push_str(FUSION_POLICY_TOOL_HINT);
            tool.description = Some(std::borrow::Cow::Owned(desc));
        }
    }
    tools
}

/// The two tools that accept an optional Issue #3372 `fusion_policy` param.
#[cfg(feature = "semantic-retrieval-fusion")]
pub(crate) const FUSION_POLICY_TOOLS: &[&str] = &["find_similar", "hybrid_query"];

/// Whether `name` accepts the Issue #3372 `fusion_policy` param.
#[cfg(feature = "semantic-retrieval-fusion")]
pub(crate) fn is_fusion_policy_tool(name: &str) -> bool {
    FUSION_POLICY_TOOLS.contains(&name)
}

/// Inject the optional Issue #3372 `fusion_policy` object parameter into a
/// tool's generated JSON `inputSchema.properties`. Optional, so `required` is
/// untouched. Idempotent.
#[cfg(feature = "semantic-retrieval-fusion")]
fn inject_fusion_policy_schema_params(
    schema: &mut Arc<serde_json::Map<String, serde_json::Value>>,
) {
    let schema = Arc::make_mut(schema);
    let props = schema
        .entry("properties".to_string())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    let Some(props) = props.as_object_mut() else {
        return;
    };
    props.entry("fusion_policy".to_string()).or_insert_with(|| {
        json!({
            "type": "object",
            "description": "Optional provenance-weighted fusion policy (Issue #3372): re-rank \
                candidates by a weighted mean of vector similarity, provenance confidence, and \
                temporal recency instead of similarity alone, attaching a per-result \
                `score_breakdown`. Omit for unchanged (similarity-only) behavior. Invalid weights \
                return INVALID_ARGUMENT.",
            "properties": {
                "w_similarity": { "type": "number", "minimum": 0 },
                "w_confidence": { "type": "number", "minimum": 0 },
                "w_recency": { "type": "number", "minimum": 0 },
                "neutral_confidence": { "type": "number", "minimum": 0, "maximum": 1 },
                "recency_half_life_secs": { "type": "number", "exclusiveMinimum": 0 }
            }
        })
    });
}

/// Uniform description suffix documenting the `fusion_policy` parameter
/// (Issue #3372), appended to `find_similar` / `hybrid_query`.
#[cfg(feature = "semantic-retrieval-fusion")]
const FUSION_POLICY_TOOL_HINT: &str = " Optional provenance-weighted fusion (Issue #3372): pass \
    `fusion_policy` (an object with any of `w_similarity`, `w_confidence`, `w_recency` \
    (each >= 0), `neutral_confidence` (in [0,1]), `recency_half_life_secs` (> 0)) to re-rank \
    results by a weighted mean of vector similarity, provenance confidence, and temporal recency; \
    each result then carries a `score_breakdown`. Invalid weights return INVALID_ARGUMENT. Omit \
    for unchanged similarity-only behavior.";

/// Inject the four optional Issue #3348 provenance-filter parameters into a
/// tool's generated JSON `inputSchema.properties`, so a client introspecting
/// the schema discovers them with correct types. All are optional, so
/// `required` is untouched. Idempotent.
fn inject_provenance_filter_schema_params(
    schema: &mut Arc<serde_json::Map<String, serde_json::Value>>,
) {
    let schema = Arc::make_mut(schema);
    let props = schema
        .entry("properties".to_string())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    let Some(props) = props.as_object_mut() else {
        return;
    };
    props
        .entry("provenance_source".to_string())
        .or_insert_with(|| {
            json!({
                "type": "string",
                "description": "Optional provenance filter (Issue #3348): keep only facts whose \
                    write-time provenance source exactly equals this value. Combine with \
                    'provenance_sources' (any-of) and/or 'min_confidence' (AND).",
            })
        });
    props
        .entry("provenance_sources".to_string())
        .or_insert_with(|| {
            json!({
                "type": "array",
                "items": { "type": "string" },
                "description": "Optional provenance filter (Issue #3348): keep facts whose \
                    provenance source is ANY of these values (unioned with 'provenance_source'). \
                    An empty list is rejected as INVALID_ARGUMENT.",
            })
        });
    props
        .entry("min_confidence".to_string())
        .or_insert_with(|| {
            json!({
                "type": "number",
                "minimum": 0.0,
                "maximum": 1.0,
                "description": "Optional provenance filter (Issue #3348): keep only facts whose \
                    recorded confidence is >= this INCLUSIVE threshold, in [0.0, 1.0]. \
                    Out-of-range/NaN is rejected as INVALID_ARGUMENT.",
            })
        });
    props
        .entry("include_unattributed".to_string())
        .or_insert_with(|| {
            json!({
                "type": "boolean",
                "description": "Optional provenance filter (Issue #3348): when true, facts with NO \
                    recorded provenance bundle are re-included despite an active provenance filter \
                    (default false = excluded).",
            })
        });
}

/// Does this tool's input schema have the `as_of_*` parameters?
fn takes_as_of(tool: &Tool) -> bool {
    tool.input_schema
        .get("properties")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|props| {
            as_of_guard::AS_OF_KEYS
                .iter()
                .all(|key| props.contains_key(*key))
        })
}

/// Uniform description suffix documenting the provenance-filter parameters
/// (Issue #3348), appended to every filterable read tool.
const PROVENANCE_FILTER_TOOL_HINT: &str = " Optional provenance filter (Issue #3348): pass \
    `provenance_source` (exact) and/or `provenance_sources` (any-of) and/or `min_confidence` \
    (inclusive lower bound in [0,1]) to return only facts whose write-time provenance meets your \
    bar; the constraints are ANDed. The filter is evaluated on the version the tool \
    returns. Facts with no recorded provenance are excluded unless \
    `include_unattributed: true`. Invalid values (confidence out of [0,1], empty source list) \
    return INVALID_ARGUMENT naming the field. Omit for unchanged behavior.";

/// Inject the three optional Issue #3353 token-budget parameters into a tool's
/// generated JSON `inputSchema.properties`, so a client that introspects the
/// schema (not just the prose description) discovers them with correct types.
/// All three are optional, so `required` is deliberately left untouched. Idempotent.
fn inject_budget_schema_params(schema: &mut Arc<serde_json::Map<String, serde_json::Value>>) {
    let schema = Arc::make_mut(schema);
    let props = schema
        .entry("properties".to_string())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    let Some(props) = props.as_object_mut() else {
        return;
    };
    props
        .entry("max_response_tokens".to_string())
        .or_insert_with(|| {
            json!({
                "type": "integer",
                "minimum": 1,
                "description": "Optional (Issue #3353): cap the response at approximately this \
                    many tokens (estimated as ceil(utf8_bytes/4)). The serialized response, \
                    including its truncation metadata, is guaranteed to fit.",
            })
        });
    props
        .entry("max_response_bytes".to_string())
        .or_insert_with(|| {
            json!({
                "type": "integer",
                "minimum": 1,
                "description": "Optional (Issue #3353): byte-exact cap on the serialized response. \
                    When both this and max_response_tokens are given, the tighter bound wins.",
            })
        });
    props
        .entry("priority_properties".to_string())
        .or_insert_with(|| {
            json!({
                "type": "array",
                "items": { "type": "string" },
                "description": "Optional (Issue #3353): property keys to protect from elision at \
                    every degradation rung when a response budget is active.",
            })
        });
}

/// Uniform description suffix documenting the token-budget parameters
/// (Issue #3353), appended to every budgetable read tool.
const BUDGET_TOOL_HINT: &str = " Optional token budget (Issue #3353): pass \
    `max_response_tokens` (estimated as ceil(utf8_bytes/4)) or the byte-exact \
    `max_response_bytes` to cap the response size; the serialized response \
    (including its truncation metadata) is guaranteed to fit. Over budget, the \
    response degrades deterministically (elide bulky property values → per-entity \
    summaries → counts-plus-handles), carrying a `budget` block naming the rung \
    applied and a fetch handle at every elision site. Protect specific properties \
    with `priority_properties`. A budget too small for the minimal response \
    returns INVALID_ARGUMENT stating the minimum viable budget. Omit for \
    unchanged (row-limit) behavior.";

/// The MCP server instructions `initialize` returns. A client can put them in
/// the model's system prompt.
///
/// Shared by every MCP surface: this stdio server and the `aletheia-server`
/// daemon's `/mcp` endpoint (via autumn-web's `mcp_instructions`), so a
/// client sees the same text on either transport.
pub const SERVER_INSTRUCTIONS: &str = "AletheiaDB MCP Server - A bi-temporal graph database with vector search. \
     Use the provided tools to query and manipulate graph data with full \
     temporal versioning and vector similarity search capabilities.";

impl ServerHandler for AletheiaMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::LATEST)
            .with_server_info(Implementation::from_build_env())
            .with_instructions(SERVER_INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, RmcpErrorData> {
        Ok(ListToolsResult {
            tools: tool_definitions(),
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, RmcpErrorData> {
        let args = request
            .arguments
            .map(serde_json::Value::Object)
            .unwrap_or(serde_json::Value::Null);

        // `await_changes` is an event-driven long-poll (Issue #3673): route it
        // through the async dispatch so the suspended future pins NO worker thread
        // and drops (freeing its per-principal slot) the moment the caller's
        // future is cancelled on disconnect. It is deliberately excluded from the
        // #3353/#3368/#3360 wrappers `dispatch_tool` applies, so bypassing them
        // changes nothing but the wait mechanism — but auth must still be enforced
        // here to mirror `dispatch_tool`.
        if request.name.as_ref() == "await_changes" {
            if let Err(err) = self.auth.authorize_tool("await_changes") {
                return Ok(self.error_result(err).into_result().into());
            }
            if let Some(err) = as_of_guard::refuse_unsupported("await_changes", &args) {
                return Ok(self.error_result(err).into_result().into());
            }
            let result = self.dispatch_await_changes_async(args, None).await;
            return Ok(self.reauthorize_after_wait(result).into());
        }

        Ok(self.dispatch_tool(request.name.as_ref(), args).into())
    }
}

#[cfg(test)]
mod server_unit_tests;

#[cfg(test)]
mod protocol_tests;

#[cfg(test)]
mod tool_path_tests;
#[cfg(test)]
mod unscoped_path_tests;

#[cfg(test)]
mod node_tool_tests;

#[cfg(test)]
mod edge_tool_tests;

#[cfg(test)]
mod as_of_refusal_tests;

#[cfg(test)]
mod unknown_argument_tests;

#[cfg(test)]
mod temporal_tool_tests;

#[cfg(test)]
mod graph_read_tool_tests;

#[cfg(test)]
mod scan_tool_tests;

#[cfg(test)]
mod vector_property_tests;

#[cfg(test)]
mod cursor_tool_tests;

#[cfg(test)]
mod namespace_tool_tests;

#[cfg(test)]
mod fetch_handle_tests;

#[cfg(test)]
mod embedding_tool_tests;

#[cfg(test)]
mod property_json_tool_tests;

#[cfg(test)]
mod similar_tool_tests;

#[cfg(test)]
mod schema_lineage_tool_tests;

#[cfg(test)]
mod changes_tool_tests;

#[cfg(test)]
mod hybrid_query_tests;

#[cfg(test)]
mod query_tool_tests;

#[cfg(test)]
mod query_rows_tests;

#[cfg(test)]
mod provenance_reasoning_tool_tests;

#[cfg(all(test, feature = "semantic-search"))]
mod semantic_search_tool_tests;

#[cfg(test)]
mod version_id_tool_tests;

#[cfg(test)]
mod non_finite_wrapper_tests;
