//! Refuses an argument that a create, update, retract or delete tool does not
//! take.
//!
//! The request structs ignore unknown keys. On a write, the dropped key is
//! usually the point of the call: a `valid_from` (the name the responses use)
//! instead of `valid_time` commits the fact as true from now on, and the
//! caller reads "success". A `valid_to` on a retraction ends the fact now, and a
//! second retraction cannot correct the date. The history is append-only, so the wrong period
//! stays on record. The advertised input schema decides what a tool takes.

use std::collections::HashMap;
use std::sync::LazyLock;

use serde_json::{Map, Value, json};

use super::error::{McpError, McpErrorCode};
use super::server::tool_definitions;

/// `details.reason` of the refusal.
const REASON: &str = "unknown_argument";

/// The tools that refuse an unknown argument.
const CHECKED_TOOLS: [&str; 10] = [
    "create_node",
    "update_node",
    "create_edge",
    "update_edge",
    "retract_node",
    "retract_edge",
    "delete_node",
    "delete_edge",
    "delete_node_cascade",
    BATCH_TOOL,
];

/// Checked only with the `embeddings` feature. Without it, these tools answer
/// that they are unavailable, whatever the arguments.
const EMBEDDING_TOOLS: [&str; 2] = ["create_node_with_embedding", "update_node_embedding"];

/// Not in a schema, but accepted and ignored: reads return this key in a
/// provenance bundle, and the server stamps its own value on a write
/// (Issue #3350). A caller that copies a bundle into a write sends it back.
const STAMPED_BY_SERVER: (&str, &str) = ("provenance", "principal");

const BATCH_TOOL: &str = "apply_batch";

/// The input schema of each checked tool. Built on the first write, because
/// generating every schema is not cheap.
static SCHEMAS: LazyLock<HashMap<String, Value>> = LazyLock::new(|| {
    tool_definitions()
        .into_iter()
        .filter(|tool| takes_only_known_arguments(&tool.name))
        .map(|tool| {
            let schema = Value::Object(tool.input_schema.as_ref().clone());
            (tool.name.into_owned(), schema)
        })
        .collect()
});

/// Does `tool` refuse an argument that its schema does not list?
pub(super) fn takes_only_known_arguments(tool: &str) -> bool {
    CHECKED_TOOLS.contains(&tool)
        || (cfg!(feature = "embeddings") && EMBEDDING_TOOLS.contains(&tool))
}

/// The refusal for the first argument in `args` that `tool` does not take, at
/// any depth. `None` for a tool that is not checked.
///
/// A null value counts as absent. The keys of a `properties` map are the
/// caller's, so they are not checked. A call without a required argument
/// passes: it cannot write, and its handler names the missing field (over plain
/// HTTP, with status 422).
pub(super) fn refuse_unknown(tool: &str, args: &Value) -> Option<McpError> {
    if !takes_only_known_arguments(tool) {
        return None;
    }
    let root = SCHEMAS.get(tool)?;
    let mut required = root.get("required")?.as_array()?.iter();
    if required.any(|key| key.as_str().is_none_or(|key| args.get(key).is_none())) {
        return None;
    }
    if tool == BATCH_TOOL
        && let Some((index, op, unknown)) = unknown_in_batch(root, args)
    {
        let mut details = unknown.details(tool, &format!("operations[{index}]."));
        details.insert("failed_op_index".to_owned(), json!(index));
        let message = format!("Operation {index}: {}", unknown.message(op));
        return Some(invalid(message, details));
    }
    let unknown = find_unknown(root, root, "", args)?;
    let details = unknown.details(tool, "");
    Some(invalid(unknown.message(tool), details))
}

fn invalid(message: String, details: Map<String, Value>) -> McpError {
    McpError::new(McpErrorCode::InvalidArgument, message).details(Value::Object(details))
}

/// An argument that the schema does not list.
struct Unknown {
    /// The object that holds it, such as `provenance`. Empty at the top level.
    parent: String,
    key: String,
    /// What that object takes, sorted.
    accepted: Vec<String>,
}

impl Unknown {
    fn message(&self, tool: &str) -> String {
        let Self { parent, key, .. } = self;
        let owner = if parent.is_empty() {
            format!("`{tool}`")
        } else {
            format!("`{parent}` of `{tool}`")
        };
        let accepted = self.accepted.join("`, `");
        format!("{owner} does not take `{key}`. It takes `{accepted}`. Nothing was written.")
    }

    fn details(&self, tool: &str, prefix: &str) -> Map<String, Value> {
        let Self { parent, key, .. } = self;
        let dot = if parent.is_empty() { "" } else { "." };
        let mut details = Map::new();
        details.insert(
            "field".to_owned(),
            json!(format!("{prefix}{parent}{dot}{key}")),
        );
        details.insert("tool".to_owned(), json!(tool));
        details.insert("reason".to_owned(), json!(REASON));
        details.insert("accepted".to_owned(), json!(self.accepted));
        details
    }

    /// The same argument, seen from the object that holds `segment`.
    fn inside(mut self, segment: &str) -> Self {
        let dot = if self.parent.is_empty() || self.parent.starts_with('[') {
            ""
        } else {
            "."
        };
        self.parent = format!("{segment}{dot}{}", self.parent);
        self
    }
}

/// The first unknown argument of an operation, with the index and the name of
/// the operation.
///
/// An operation with an unknown `op` passes, so the batch parser reports it.
fn unknown_in_batch<'a>(root: &Value, args: &'a Value) -> Option<(usize, &'a str, Unknown)> {
    let operation = resolve(root, root.pointer("/properties/operations/items")?);
    let variants = operation.get("oneOf")?.as_array()?;
    args.get("operations")?
        .as_array()?
        .iter()
        .enumerate()
        .find_map(|(index, value)| {
            let op = value.get("op")?.as_str()?;
            let schema = variants
                .iter()
                .find(|variant| variant.pointer("/properties/op/const") == Some(&json!(op)))?;
            Some((index, op, find_unknown(root, schema, "", value)?))
        })
}

/// The first key of `value`, at any depth, that `schema` does not list.
/// `name` is the argument that holds `value`, empty at the top level.
fn find_unknown(root: &Value, schema: &Value, name: &str, value: &Value) -> Option<Unknown> {
    let schema = resolve(root, schema);
    match value {
        Value::Object(fields) => {
            // A map with free keys, such as `properties`, lists none.
            let known = schema.get("properties")?.as_object()?;
            fields
                .iter()
                .filter(|(key, value)| {
                    !value.is_null() && (name, key.as_str()) != STAMPED_BY_SERVER
                })
                .find_map(|(key, value)| {
                    let Some(schema) = known.get(key) else {
                        let mut accepted: Vec<_> = known.keys().cloned().collect();
                        accepted.sort_unstable();
                        return Some(Unknown {
                            parent: String::new(),
                            key: key.clone(),
                            accepted,
                        });
                    };
                    find_unknown(root, schema, key, value).map(|unknown| unknown.inside(key))
                })
        }
        Value::Array(items) => {
            let schema = schema.get("items")?;
            items.iter().enumerate().find_map(|(index, item)| {
                find_unknown(root, schema, name, item)
                    .map(|unknown| unknown.inside(&format!("[{index}]")))
            })
        }
        _ => None,
    }
}

/// Follow a `$ref`, and take the non-null side of an optional field.
fn resolve<'a>(root: &'a Value, schema: &'a Value) -> &'a Value {
    let schema = schema
        .get("anyOf")
        .and_then(Value::as_array)
        .and_then(|sides| sides.iter().find(|side| side.get("$ref").is_some()))
        .unwrap_or(schema);
    schema
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|reference| root.pointer(reference.strip_prefix('#')?))
        .unwrap_or(schema)
}
