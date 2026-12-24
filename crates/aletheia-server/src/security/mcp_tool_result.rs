//! Set `isError` on a failed `tools/call` (Issue #4010).
//!
//! The MCP specification reports a tool failure in the tool result, with
//! `isError: true`. autumn derives that flag from the handler's HTTP status,
//! but the tool handlers answer a failure with HTTP 200 and the error envelope
//! as the body. [`flag_tool_error`] reads the result autumn built and sets the
//! flag when its text is an error envelope. The text does not change.
//!
//! Only the server writes the top-level keys of a tool payload (user properties
//! are nested), so stored data cannot make a successful result look like a
//! failure.

use aletheiadb::http::AletheiaHttpError;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{HeaderValue, Response};
use axum::response::IntoResponse;
use serde::Deserialize;
use serde_json::Value;

/// The key every error envelope has, as it reads inside the JSON-RPC body: the
/// tool payload is a JSON document in a JSON string, so its quotes are escaped.
const ESCAPED_ERROR_KEY: &str = r#"\"error\""#;

/// The part of a tool payload that tells a failure from a success. All other
/// keys are skipped, not stored.
#[derive(Deserialize)]
struct ToolPayload {
    error: Value,
}

/// `response`, with `result.isError` set to `true` when the tool result it
/// carries is an error envelope.
///
/// A response that is not JSON (an SSE stream) passes through unread.
pub(crate) async fn flag_tool_error(response: Response<Body>) -> Response<Body> {
    if !is_json(&response) {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    // autumn caps the tool result, and the body is already in memory.
    let Ok(bytes) = to_bytes(body, usize::MAX).await else {
        return AletheiaHttpError::Internal("tool result body failed mid-read".to_owned())
            .into_response();
    };
    let Some(flagged) = flagged_body(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    if parts.headers.contains_key(CONTENT_LENGTH) {
        parts
            .headers
            .insert(CONTENT_LENGTH, HeaderValue::from(flagged.len()));
    }
    Response::from_parts(parts, Body::from(flagged))
}

/// `true` when the response body is `application/json`.
fn is_json(response: &Response<Body>) -> bool {
    response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"))
}

/// The JSON-RPC body with `isError: true`, or `None` when it must not change.
fn flagged_body(bytes: &Bytes) -> Option<Vec<u8>> {
    // Most results are successes. Skip the parse when no error key is present.
    if !std::str::from_utf8(bytes).ok()?.contains(ESCAPED_ERROR_KEY) {
        return None;
    }
    let mut message: Value = serde_json::from_slice(bytes).ok()?;
    let result = message.get_mut("result")?;
    let text = result.pointer("/content/0/text")?.as_str()?;
    if result.get("isError") != Some(&Value::Bool(false)) || !is_error_envelope(text) {
        return None;
    }
    *result.get_mut("isError")? = Value::Bool(true);
    serde_json::to_vec(&message).ok()
}

/// `true` when `text` is a JSON object with the error envelope in `error`:
/// a string `code`, a string `message`, and a boolean `retriable`.
fn is_error_envelope(text: &str) -> bool {
    serde_json::from_str::<ToolPayload>(text).is_ok_and(|ToolPayload { error }| {
        error["code"].is_string() && error["message"].is_string() && error["retriable"].is_boolean()
    })
}

#[cfg(test)]
mod tests;
