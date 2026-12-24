//! Refuses `as_of_*` arguments on a tool that does not take them.
//!
//! The request structs ignore unknown keys, so without this check a tool
//! that reads the current state accepts `as_of_valid_time` and answers with
//! the current state: a wrong answer with no error. The tools that take
//! `as_of_*` advertise it in their input schema, so that schema decides.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use serde_json::{Value, json};

use super::error::{McpError, McpErrorCode};
use super::server::tool_definitions;

/// The bi-temporal coordinates of `traverse`, `get_schema` and others.
pub(super) const AS_OF_KEYS: [&str; 2] = ["as_of_valid_time", "as_of_transaction_time"];

/// `details.reason` of the refusal.
const REASON: &str = "as_of_not_supported";

/// The parameter names each tool advertises. Built on the first call that has
/// an `as_of_*` key, because generating every schema is not cheap.
static ADVERTISED: LazyLock<HashMap<String, HashSet<String>>> = LazyLock::new(|| {
    tool_definitions()
        .into_iter()
        .map(|tool| {
            let params = tool
                .input_schema
                .get("properties")
                .and_then(Value::as_object)
                .map(|properties| properties.keys().cloned().collect())
                .unwrap_or_default();
            (tool.name.into_owned(), params)
        })
        .collect()
});

/// How to ask `tool` for a past state: the sentence for the caller, and the
/// tools it names.
pub(super) fn past_state_hint(tool: &str) -> (&'static str, &'static [&'static str]) {
    match tool {
        "get_node" => (
            "For a past state, call `get_node_at_time`.",
            &["get_node_at_time"],
        ),
        "get_edge" => (
            "For a past state, call `get_edge_at_time`.",
            &["get_edge_at_time"],
        ),
        "list_nodes" => (
            "For a past state, call `find_nodes_at_time`.",
            &["find_nodes_at_time"],
        ),
        "get_outgoing_edges" | "get_incoming_edges" | "list_edges" => (
            "For a past state, call `traverse`, which takes `as_of_*` and a `direction`.",
            &["traverse"],
        ),
        "count_nodes" | "count_edges" => (
            "For past counts, call `get_schema`, which takes `as_of_*`.",
            &["get_schema"],
        ),
        "query" => (
            "For a past state, put an AS OF clause in the statement.",
            &[],
        ),
        _ => (
            "For a past state, call `get_node_at_time`, `find_nodes_at_time` or `traverse`.",
            &["get_node_at_time", "find_nodes_at_time", "traverse"],
        ),
    }
}

/// The refusal for the first `as_of_*` argument that `tool` does not take.
///
/// A null value counts as absent. An unknown tool passes, so the dispatcher
/// answers its own NOT_FOUND.
pub(super) fn refuse_unsupported(tool: &str, args: &Value) -> Option<McpError> {
    let present = |key: &str| args.get(key).is_some_and(|value| !value.is_null());
    if !AS_OF_KEYS.into_iter().any(present) {
        return None;
    }
    let params = ADVERTISED.get(tool)?;
    let field = AS_OF_KEYS
        .into_iter()
        .find(|key| present(key) && !params.contains(*key))?;

    // `hybrid_query` has a `valid_time`, but reads it only together with
    // `transaction_time` and `start_node_id`, so it is not a substitute.
    let own_name = field.trim_start_matches("as_of_");
    let (hint, use_instead) = if tool != "hybrid_query" && params.contains(own_name) {
        (format!("Its parameter is `{own_name}`."), &[][..])
    } else if let Some(other) = AS_OF_KEYS.into_iter().find(|key| params.contains(*key)) {
        (format!("It takes `{other}` only."), &[][..])
    } else {
        let (hint, use_instead) = past_state_hint(tool);
        (hint.to_string(), use_instead)
    };
    Some(
        McpError::new(
            McpErrorCode::InvalidArgument,
            format!("`{tool}` does not take `{field}`. {hint}"),
        )
        .details(json!({
            "field": field,
            "tool": tool,
            "reason": REASON,
            "use_instead": use_instead,
        })),
    )
}
