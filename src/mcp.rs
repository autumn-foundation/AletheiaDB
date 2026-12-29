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
//! use rmcp::{ServiceExt, transport::stdio};
//! use std::sync::Arc;
//!
//! let db = Arc::new(AletheiaDB::new()?);
//! let server = AletheiaMcpServer::new(db);
//! server.serve(stdio()).await?.waiting().await?;
//! ```

mod as_of_guard;
mod at_time_hint;
mod auth;
mod batch;
mod budget;
mod cursor;
mod error;
mod limits;
mod page;
pub mod proxy;
mod read_point;
mod resume;
mod server;
mod tool_error;
mod tools;
mod unknown_argument;
mod version_id_hint;

pub use auth::{McpAuthConfig, validate_mcp_auth_startup};
pub use batch::{ApplyBatchRequest, BatchNodeRef, BatchOperation};
pub use error::{McpError, McpErrorCode};
pub use limits::{
    EffectiveQueryLimits, LimitCountsSnapshot, LimitDimension, LimitOverrideError,
    QueryLimitsConfig, QueryLimitsOverride,
};
pub use server::{AletheiaMcpServer, SERVER_INSTRUCTIONS};

// Re-export tool request/response types for testing (alphabetically sorted)
pub use tools::{
    AwaitChangesRequest, CountEdgesRequest, CountNodesRequest, CreateEdgeRequest,
    CreateNamespaceRequest, CreateNodeRequest, CreateNodeWithEmbeddingRequest,
    DatabaseStatsRequest, DeleteEdgeRequest, DeleteNodeCascadeRequest, DeleteNodeRequest,
    DescribeNamespaceRequest, DesignateSubjectRequest, DesignationTargetInput,
    DropPropertyIndexRequest, EmbedQueryRequest, EmbedTextRequest, EnablePropertyIndexRequest,
    EnableUniqueConstraintRequest, EnableVectorIndexRequest, EraseSubjectRequest,
    FindNodesAtTimeRequest, FindSimilarRequest, GetEdgeAtTimeRequest, GetEdgeHistoryRequest,
    GetEdgeRequest, GetIncomingEdgesRequest, GetNodeAtTimeRequest, GetNodeHistoryRequest,
    GetNodeRequest, GetOutgoingEdgesRequest, GetSchemaRequest, HybridQueryRequest,
    LineageQueryRequest, ListChangesRequest, ListEdgesRequest, ListNamespacesRequest,
    ListNodesRequest, ListPropertyIndexesRequest, ListUniqueConstraintsRequest,
    ListVectorIndexesRequest, PropertyIndexKindArg, ProvenanceRequest, QueryRequest,
    RetractEdgeRequest, RetractNodeRequest, SemanticSearchRequest, TemporalBounds,
    TemporalExtentRequest, TraverseRequest, UpdateEdgeRequest, UpdateNodeEmbeddingRequest,
    UpdateNodeRequest,
};

#[cfg(test)]
mod auth_tests;
#[cfg(test)]
mod tests;
