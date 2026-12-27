//! Parallel cursors: one large scan, split into several cursors that clients
//! read at the same time (`parallel` on `list_nodes`, `find_nodes_at_time` and
//! `query`).
//!
//! A cursor scan reads its start nodes in id order, so each cursor gets its own
//! range of ids. The ranges have no gap and no overlap, and all cursors carry
//! one snapshot. Together they return every row of the scan exactly once,
//! whatever is written in the meantime. A cursor of a set is otherwise like any
//! other: it has its own live slot, expiry and page position.

use std::ops::Range;

use serde_json::{Map, Value, json};

use super::{AletheiaMcpServer, CursorPage};
use crate::mcp::error::{McpError, McpErrorCode};
use crate::mcp::tool_error::ToolResult;
use crate::storage::historical::NO_END;

/// The most cursors one call opens.
pub(super) const MAX_PARALLEL_CURSORS: usize = 64;

impl AletheiaMcpServer {
    /// The `parallel` argument: how many cursors to open.
    pub(super) fn parallel_arg(args: &Value) -> Result<Option<usize>, McpError> {
        match args.get("parallel") {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| (1..=MAX_PARALLEL_CURSORS).contains(n))
                .map(Some)
                .ok_or_else(|| {
                    McpError::new(
                        McpErrorCode::InvalidArgument,
                        format!(
                            "'parallel' must be a whole number from 1 to {MAX_PARALLEL_CURSORS}, \
                             not {value}"
                        ),
                    )
                }),
        }
    }

    /// [`Self::parallel_arg`] with the error as a tool result.
    pub(super) fn arg_parallel(&self, args: &Value) -> ToolResult<Option<usize>> {
        Self::parallel_arg(args).map_err(|e| self.error_result(e))
    }

    /// Refuse `parallel` on a tool whose scan has one start node.
    pub(super) fn reject_parallel(&self, tool: &str, args: &Value) -> ToolResult<()> {
        if args.get("parallel").is_none_or(Value::is_null) {
            return Ok(());
        }
        Err(self.invalid_argument(&format!(
            "`{tool}` does not take `parallel`, because it reads from one start node. `list_nodes`, \
             `find_nodes_at_time` and `query` take it."
        )))
    }

    /// Open one cursor on the scan of `page` for each range of start-node ids.
    /// Returns the paging fields of the response, which has no rows.
    pub(super) fn open_parallel_cursors(
        &self,
        mut page: CursorPage<'_>,
        filters: &Value,
        ranges: Vec<Range<u64>>,
    ) -> ToolResult<Map<String, Value>> {
        let payloads = ranges
            .into_iter()
            .map(|ids| {
                page.until = (ids.end != NO_END).then_some(ids.end);
                let mut payload = Self::cursor_payload(&page, filters.clone());
                payload.after = ids.start.checked_sub(1);
                payload
            })
            .collect();
        let tokens = self
            .cursors
            .issue_new(payloads)
            .map_err(|e| self.error_result(e))?;

        let mut obj = Map::new();
        obj.insert("paging".to_string(), json!("parallel_cursors"));
        obj.insert("has_more".to_string(), json!(true));
        obj.insert("cursors".to_string(), json!(tokens));
        obj.insert(
            "cursor_ttl_seconds".to_string(),
            json!(self.cursors.ttl().as_secs()),
        );
        Self::insert_cursor_snapshot(&mut obj, page.snapshot);
        Ok(obj)
    }
}

#[cfg(test)]
mod tests;
