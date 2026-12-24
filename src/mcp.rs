//! MCP (Model Context Protocol) server for AletheiaDB.
//!
//! This module exposes AletheiaDB's capabilities through the Model Context Protocol,
//! enabling LLMs like Claude to interact with the database for:
//! - Graph operations (nodes, edges, traversals)
//! - Vector similarity search
//! - Bi-temporal queries
//! - Hybrid queries combining all three
//!
//! # Quick Start
//!
//! Run the MCP server as a binary:
//! ```bash
//! cargo run --bin aletheia-mcp --features mcp-server
//! ```
//!
//! Or use it programmatically:
//! ```ignore
//! use aletheiadb::mcp::AletheiaMcpServer;
//! use aletheiadb::AletheiaDB;
//! use std::sync::Arc;
//!
//! let db = Arc::new(AletheiaDB::new()?);
//! let server = AletheiaMcpServer::new(db);
//! server.serve_stdio().await?;
//! ```

mod at_time_hint;
mod auth;
mod batch;
mod budget;
mod cursor;
mod error;
mod limits;
pub mod proxy;
mod server;
mod tool_error;
mod tools;

pub use auth::{McpAuthConfig, validate_mcp_auth_startup};
pub use batch::{ApplyBatchRequest, BatchNodeRef, BatchOperation};
pub use error::{McpError, McpErrorCode};
pub use limits::{
    EffectiveQueryLimits, LimitCountsSnapshot, LimitDimension, LimitOverrideError,
    QueryLimitsConfig, QueryLimitsOverride,
};
#[doc(hidden)]
pub use server::prospect_pool;
pub use server::{AletheiaMcpServer, SERVER_INSTRUCTIONS}; // PROSPECT APPARATUS, never merges

// Re-export tool request/response types for testing (alphabetically sorted)
pub use tools::{
    AwaitChangesRequest, CountEdgesRequest, CountNodesRequest, CreateEdgeRequest,
    CreateNamespaceRequest, CreateNodeRequest, CreateNodeWithEmbeddingRequest,
    DatabaseStatsRequest, DeleteEdgeRequest, DeleteNodeCascadeRequest, DeleteNodeRequest,
    DescribeNamespaceRequest, DesignateSubjectRequest, DesignationTargetInput, EmbedQueryRequest,
    EmbedTextRequest, EnableUniqueConstraintRequest, EnableVectorIndexRequest, EraseSubjectRequest,
    FindNodesAtTimeRequest, FindSimilarRequest, GetEdgeAtTimeRequest, GetEdgeHistoryRequest,
    GetEdgeRequest, GetIncomingEdgesRequest, GetNodeAtTimeRequest, GetNodeHistoryRequest,
    GetNodeRequest, GetOutgoingEdgesRequest, GetSchemaRequest, HybridQueryRequest,
    LineageQueryRequest, ListChangesRequest, ListEdgesRequest, ListNamespacesRequest,
    ListNodesRequest, ListUniqueConstraintsRequest, ListVectorIndexesRequest, ProvenanceRequest,
    QueryRequest, RetractEdgeRequest, RetractNodeRequest, SemanticSearchRequest, TemporalBounds,
    TemporalExtentRequest, TraverseRequest, UpdateEdgeRequest, UpdateNodeEmbeddingRequest,
    UpdateNodeRequest,
};

#[cfg(test)]
mod auth_tests;
#[cfg(test)]
mod tests;
