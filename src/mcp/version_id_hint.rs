//! A recovery hint for a version diff that names a version the entity does
//! not have.
//!
//! `get_node_history` lists a `version_id` and a `version_number` for each
//! version, and the diff tools take the id. A caller that passes the number
//! gets an id that does not exist, or that belongs to another entity. The
//! hint says which argument is wrong and lists the ids the entity has.

use serde_json::json;

use crate::core::history::EntityHistory;
use crate::core::id::VersionId;

use super::at_time_hint::EntityKind;
use super::error::{McpError, McpErrorCode};

/// `details.reason` of the hint.
const REASON: &str = "version_id_not_in_history";

/// The most versions the hint lists, newest last.
const MAX_LISTED: usize = 20;

/// The hint for a diff of `from` and `to`, or `None` when the history is empty
/// or has both, so the caller keeps the original error.
pub(super) fn unknown_version(
    kind: EntityKind,
    id: u64,
    history: &EntityHistory,
    from: VersionId,
    to: VersionId,
) -> Option<McpError> {
    let versions = &history.versions;
    if versions.is_empty() {
        return None;
    }
    let (field, version) = [("from_version", from), ("to_version", to)]
        .into_iter()
        .find(|(_, wanted)| versions.iter().all(|v| v.version_id != *wanted))?;
    let listed: Vec<_> = versions
        .iter()
        .skip(versions.len().saturating_sub(MAX_LISTED))
        .map(|v| {
            json!({
                "version_number": v.version_number,
                "version_id": v.version_id.as_u64(),
            })
        })
        .collect();
    let tool = kind.history_tool();
    let version = version.as_u64();
    Some(
        McpError::new(
            McpErrorCode::NotFound,
            format!(
                "{noun} {id} has no version with `version_id` {version}. `{field}` takes a \
                 `version_id`, not a `version_number`. Call {tool} to list both.",
                noun = kind.noun(),
            ),
        )
        .details(json!({
            kind.id_key(): id,
            "field": field,
            "version_id": version,
            "reason": REASON,
            "versions": listed,
            "version_count": versions.len(),
            "history_tool": tool,
        })),
    )
}
