//! A failed MCP tool call, carried through handlers with `?`.
//!
//! Tool handlers answer every request with an rmcp [`CallToolResult`], error
//! or not, so an error is rendered at the point it is detected (by
//! `invalid_argument`, `db_error`, and the other helpers on
//! `AletheiaMcpServer`). [`ToolError`] holds that rendered result, boxed so a
//! `Result<T, ToolError>` stays one pointer wide on the error side (rmcp's
//! `CallToolResult` is ~176 bytes, which `clippy::result_large_err` flags).
//!
//! A handler written as `fn run_x(&self, ..) -> ToolResult<CallToolResult>`
//! uses `?` on every helper, and the dispatcher flattens it with
//! [`ToolResultExt::into_call_result`].

use rmcp::model::CallToolResult;

/// An MCP tool failure, already rendered as the error result the client gets.
#[derive(Debug, Clone)]
pub(crate) struct ToolError(Box<CallToolResult>);

/// The return type of a fallible tool step.
pub(crate) type ToolResult<T> = std::result::Result<T, ToolError>;

impl ToolError {
    /// The rendered error result.
    pub(crate) fn into_result(self) -> CallToolResult {
        *self.0
    }
}

impl From<CallToolResult> for ToolError {
    fn from(result: CallToolResult) -> Self {
        Self(Box::new(result))
    }
}

impl From<Box<CallToolResult>> for ToolError {
    fn from(result: Box<CallToolResult>) -> Self {
        Self(result)
    }
}

impl From<ToolError> for CallToolResult {
    fn from(err: ToolError) -> Self {
        err.into_result()
    }
}

/// Flattens a finished tool step into the result the client receives.
pub(crate) trait ToolResultExt {
    /// The success value, or the rendered error.
    fn into_call_result(self) -> CallToolResult;
}

impl ToolResultExt for ToolResult<CallToolResult> {
    fn into_call_result(self) -> CallToolResult {
        self.unwrap_or_else(ToolError::into_result)
    }
}

#[cfg(test)]
mod tests;
