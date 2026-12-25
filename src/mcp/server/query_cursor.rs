//! Cursor paging for the `query` tool (`use_cursor` / `cursor`).
//!
//! The token holds the request and the position of the next page, so a
//! continuation needs no other argument. The engine side is
//! [`AletheiaDB::execute_query_page`](crate::db::AletheiaDB::execute_query_page).

use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::{Map, Value, json};

use super::{AletheiaMcpServer, CursorPage, ToolResult};
use crate::core::namespace::NamespaceScope;
use crate::core::temporal::Timestamp;
use crate::mcp::error::{McpError, McpErrorCode};
use crate::mcp::limits::EffectiveQueryLimits;
use crate::mcp::tool_error::ToolResultExt;
use crate::mcp::tools::QueryRequest;
use crate::query::Query;
use crate::query::executor::PagePosition;

/// The page of a cursor scan that one `query` call answers.
#[derive(Debug, Clone, Default)]
pub(super) struct QueryScan {
    /// The snapshot and the position to continue at. `None` for the first
    /// page.
    start: Option<((Timestamp, Timestamp), PagePosition)>,
    /// The id of the scan, empty on the first page.
    parent_cid: String,
}

impl AletheiaMcpServer {
    /// Answer the next page of the `query` scan that `token` belongs to.
    pub(super) fn resume_query(&self, token: &str) -> CallToolResult {
        match self.decode_query_cursor(token) {
            Ok((req, scan)) => match self.parse_opt_scope(&req.namespace) {
                Ok(scope) => self.run_query(req, scope, Some(scan)).into_call_result(),
                Err(result) => result.into(),
            },
            Err(e) => {
                let kind = match e.code() {
                    McpErrorCode::InvalidArgument => "invalid_request",
                    _ => "runtime_error",
                };
                let mut error = e.to_json();
                error["kind"] = json!(kind);
                CallToolResult::error(vec![ContentBlock::text(
                    json!({ "error": error }).to_string(),
                )])
            }
        }
    }

    fn decode_query_cursor(&self, token: &str) -> Result<(QueryRequest, QueryScan), McpError> {
        let mut payload = self.cursors.decode(token, "query")?;
        let snapshot = payload.snapshot()?;
        let undecodable =
            || McpError::new(McpErrorCode::InvalidArgument, "cursor token holds no query");
        let count = |key: &str| payload.filters[key].as_u64().map(|n| n as usize);
        let position = PagePosition {
            from: payload.after.map_or(0, |after| after.saturating_add(1)),
            skip: payload.off as usize,
            offset: count("offset").ok_or_else(undecodable)?,
            remaining: count("remaining").ok_or_else(undecodable)?,
        };
        let req =
            serde_json::from_value(payload.filters["request"].take()).map_err(|_| undecodable())?;
        let scan = QueryScan {
            start: Some((snapshot, position)),
            parent_cid: payload.cid,
        };
        Ok((req, scan))
    }

    /// Execute one page of a cursor scan and serialize it like any `query`
    /// response, with the paging fields added.
    pub(super) fn execute_query_scan(
        &self,
        effective: EffectiveQueryLimits,
        language: &str,
        req: &QueryRequest,
        limit: usize,
        scope: &Option<NamespaceScope>,
        scan: QueryScan,
    ) -> CallToolResult {
        // A page of no rows would never reach the end.
        let limit = limit.max(1);
        let query = match self.parse_scan_query(language, req) {
            Ok(query) => query,
            Err(result) => return result,
        };
        let (snapshot, page) = match self.db.execute_query_page(
            query,
            scope.clone(),
            scan.start,
            limit,
            Self::engine_query_limits(effective),
        ) {
            Ok(page) => page,
            Err(e) => return self.map_query_error(e, language),
        };

        let mut paging = Map::new();
        paging.insert("paging".to_string(), json!("cursor"));
        paging.insert("has_more".to_string(), json!(page.next.is_some()));
        Self::insert_cursor_snapshot(&mut paging, snapshot);
        if let Some(next) = page.next
            && let Err(result) =
                self.attach_query_cursor(&mut paging, req, limit, snapshot, scan.parent_cid, next)
        {
            return result.into();
        }
        self.query_rows_response(effective, language, page.rows, page.next.is_some(), paging)
    }

    fn attach_query_cursor(
        &self,
        paging: &mut Map<String, Value>,
        req: &QueryRequest,
        limit: usize,
        snapshot: (Timestamp, Timestamp),
        parent_cid: String,
        next: PagePosition,
    ) -> ToolResult<()> {
        let page = CursorPage {
            tool: "query",
            snapshot,
            after: None,
            total: None,
            limit,
            include_vectors: false,
            parent_cid,
        };
        let filters = json!({
            "request": req,
            "offset": next.offset,
            "remaining": next.remaining,
        });
        self.attach_cursor(paging, &page, filters, |payload| {
            payload.after = next.from.checked_sub(1);
            payload.off = next.skip as u64;
        })
    }

    /// Parse the statement of a cursor scan into a plannable query.
    fn parse_scan_query(
        &self,
        language: &str,
        req: &QueryRequest,
    ) -> Result<Query, CallToolResult> {
        if language == "aql" {
            self.refuse_aql_params(req)?;
            return crate::query::parse_query(&req.query)
                .map_err(|e| self.map_query_error(e, language));
        }
        #[cfg(feature = "cypher")]
        {
            let plan = self.plan_cypher_request(req)?;
            if let crate::cypher::CypherExecution::Query(query) = plan {
                return Ok(query);
            }
            Err(self.query_error(
                "unsupported_construct",
                "Cursor paging supports a Cypher MATCH that binds and returns one node variable. \
                 Run this statement without use_cursor and narrow it with LIMIT, or write the \
                 MATCH in AQL, which can return several variables of one path.",
                None,
                Some(language),
            ))
        }
        #[cfg(not(feature = "cypher"))]
        Err(self.cypher_unavailable())
    }
}

#[cfg(test)]
mod tests;
