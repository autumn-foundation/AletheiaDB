//! Structured MCP error codes with a retriable flag (Issue #3234).
//!
//! Every MCP tool error response is a JSON object of the shape:
//!
//! ```json
//! {
//!   "error": {
//!     "code": "NOT_FOUND",
//!     "message": "Storage error: Node not found: Node(123)",
//!     "retriable": false,
//!     "details": { "...": "optional, structured, per-code metadata" }
//!   }
//! }
//! ```
//!
//! - `code` is drawn from the small, stable [`McpErrorCode`] enum, modeled on
//!   gRPC's canonical codes. Clients branch on `code`, never on `message`.
//! - `message` preserves the human-readable free text previously returned as
//!   the whole `error` value (additive change — no information lost).
//! - `retriable` is an explicit, advisory server-side classification: `true`
//!   only for transient failure classes (timeouts, clock skew, serialization
//!   conflicts), `false` for caller-fault classes (not-found,
//!   invalid-argument, constraint violations). The client owns the retry
//!   loop; the server never retries on its behalf.
//! - `details` carries optional structured metadata (e.g. the DETACH-delete
//!   refusal's `connected_edges`, a unique violation's `existing_node_id`).
//!
//! For a database error, the code table is [`Error::classify`] in
//! `src/core/error_code.rs`. The HTTP query path and the Python SDK use the
//! same table (Issue #3899).

use crate::core::error::{Error, StorageError, TransactionError};
use crate::core::error_code::ErrorCode;

/// Stable, machine-readable error codes for the MCP surface.
///
/// The wire representation ([`McpErrorCode::as_str`]) is SCREAMING_SNAKE_CASE
/// and is a **stability contract**: codes may be added, but existing codes
/// never change meaning or spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpErrorCode {
    /// The referenced entity (node, edge, version, tool, ...) does not exist,
    /// or did not exist at the requested bi-temporal coordinate.
    NotFound,
    /// The request itself is malformed: bad JSON arguments, an out-of-range
    /// ID, an unparseable timestamp, inconsistent parameter combinations, or
    /// an invalid query statement. Fix the arguments before retrying.
    InvalidArgument,
    /// A declared uniqueness constraint rejected the write.
    ConstraintViolation,
    /// The operation is valid but the system is not in the required state:
    /// e.g. a vector index is not enabled, a node still has connected edges
    /// and `detach` was not passed, or a required build feature is not
    /// compiled in. Change the state (or the call), then retry.
    FailedPrecondition,
    /// A concurrency conflict: serialization failure, write-write conflict,
    /// aborted transaction, or duplicate ID race. Usually retriable.
    Conflict,
    /// A transient condition: query timeout, clock skew, or other
    /// should-heal-itself failure. Retriable.
    Unavailable,
    /// An unexpected internal failure (I/O, corruption, poisoned lock,
    /// serialization of a response, ...). Not retriable; report it.
    Internal,
    /// The caller is not authenticated (Issue #3350): the surface requires a
    /// credential and none was supplied, or the supplied credential is
    /// unknown or revoked. Deliberately uniform across all of those cases —
    /// the error never reveals whether a presented key exists and never
    /// echoes credential material. Not retriable as-is: obtain a valid
    /// credential, then retry.
    Unauthenticated,
    /// The caller is authenticated but their role does not permit the
    /// operation's access class (Issue #3350). `details` carries
    /// `{required_class, principal_role}`. Not retriable: the same call
    /// under the same principal can never succeed.
    PermissionDenied,
    /// A per-query resource limit was exceeded (Issue #3368): the wall-clock
    /// timeout elapsed, or the result exceeded the response-byte cap.
    /// `details` carries `{dimension, limit, consumed?}`. Retriability is
    /// case-specific and set explicitly (a read-only wall-clock timeout is
    /// retriable; a byte-cap breach is not), so the default is the
    /// conservative non-retriable — treat an unqualified `RESOURCE_EXHAUSTED`
    /// as non-retriable.
    ResourceExhausted,
}

impl McpErrorCode {
    /// The stable wire representation of this code.
    pub fn as_str(self) -> &'static str {
        match self {
            McpErrorCode::NotFound => "NOT_FOUND",
            McpErrorCode::InvalidArgument => "INVALID_ARGUMENT",
            McpErrorCode::ConstraintViolation => "CONSTRAINT_VIOLATION",
            McpErrorCode::FailedPrecondition => "FAILED_PRECONDITION",
            McpErrorCode::Conflict => "CONFLICT",
            McpErrorCode::Unavailable => "UNAVAILABLE",
            McpErrorCode::Internal => "INTERNAL",
            McpErrorCode::Unauthenticated => "UNAUTHENTICATED",
            McpErrorCode::PermissionDenied => "PERMISSION_DENIED",
            McpErrorCode::ResourceExhausted => "RESOURCE_EXHAUSTED",
        }
    }

    /// Default retriable classification for this code.
    ///
    /// `Conflict` and `Unavailable` are transient by default; every
    /// caller-fault and internal class defaults to non-retriable. Individual
    /// errors may override (e.g. a `DuplicateId` maps to `Conflict` but is
    /// *not* retriable, because retrying the same ID cannot succeed).
    pub fn default_retriable(self) -> bool {
        matches!(self, McpErrorCode::Conflict | McpErrorCode::Unavailable)
    }
}

impl std::fmt::Display for McpErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A structured MCP error payload: code + message + retriable (+ details).
#[derive(Debug, Clone)]
pub struct McpError {
    code: McpErrorCode,
    message: String,
    retriable: bool,
    details: Option<serde_json::Value>,
}

impl McpError {
    /// Build an error with the code's default retriable classification.
    pub fn new(code: McpErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retriable: code.default_retriable(),
            details: None,
        }
    }

    /// Override the retriable flag (e.g. non-retriable `Conflict`).
    pub fn retriable(mut self, retriable: bool) -> Self {
        self.retriable = retriable;
        self
    }

    /// Attach structured, per-code metadata under `error.details`.
    pub fn details(mut self, details: serde_json::Value) -> Self {
        self.details = Some(details);
        self
    }

    /// Merge a single `key`/`value` into the existing `error.details` object,
    /// preserving any structured details already present (e.g. the
    /// `{resource, current, limit}` a `from_db_error` capacity error carries).
    ///
    /// If no details object exists yet — or the existing details is not a JSON
    /// object — a fresh single-key object is created. This is the additive
    /// counterpart to [`Self::details`] (which replaces): call sites that need
    /// to enrich a classified error with call-site metadata (e.g. the batch
    /// surface's `failed_op_index`) use this so the classifier's own details are
    /// not clobbered.
    pub fn with_detail(mut self, key: impl Into<String>, value: serde_json::Value) -> Self {
        match &mut self.details {
            Some(serde_json::Value::Object(map)) => {
                map.insert(key.into(), value);
            }
            _ => {
                let mut map = serde_json::Map::new();
                map.insert(key.into(), value);
                self.details = Some(serde_json::Value::Object(map));
            }
        }
        self
    }

    /// Replace the message (e.g. to add call-site context around the
    /// classified error's own text) without changing the classification.
    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = message.into();
        self
    }

    /// The code assigned to this error.
    pub fn code(&self) -> McpErrorCode {
        self.code
    }

    /// Whether this error is advisorily retriable.
    pub fn is_retriable(&self) -> bool {
        self.retriable
    }

    /// The human-readable message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Serialize the inner error object (the value of the `"error"` key).
    pub fn to_json(&self) -> serde_json::Value {
        let mut obj = serde_json::Map::new();
        obj.insert("code".to_string(), self.code.as_str().into());
        obj.insert("message".to_string(), self.message.clone().into());
        obj.insert("retriable".to_string(), self.retriable.into());
        if let Some(details) = &self.details {
            obj.insert("details".to_string(), details.clone());
        }
        serde_json::Value::Object(obj)
    }

    /// Classify an internal database [`Error`] into an MCP error.
    ///
    /// This is the single boundary mapping from the library's `thiserror`
    /// taxonomy to the stable MCP codes; the message is always
    /// `e.to_string()`, preserving the pre-#3234 free text verbatim.
    ///
    /// Schema-constraint violations (Issue #3378) additionally carry their
    /// structured `details` here — `TypeViolation`'s `expected_type`/
    /// `actual_type`, `MissingRequiredKey`'s `missing_keys`, and
    /// `NonConformingOnEnable`'s bounded violation report — so a caller can
    /// self-repair without parsing the free-text `message`. This mirrors the
    /// `UniqueViolation` precedent (whose `existing_node_id` details are built
    /// at the `server::db_error` call site, along with its legacy top-level
    /// fields); that path is unchanged because
    /// [`ConstraintError::structured_details`] returns `None` for it.
    pub fn from_db_error(e: &Error) -> Self {
        let (code, retriable) = classify_db_error(e);
        let details = e
            .as_constraint()
            .and_then(|ce| ce.structured_details())
            .or_else(|| principal_quota_details(e))
            .or_else(|| tenant_quota_details(e))
            .or_else(|| namespace_details(e))
            .or_else(|| capacity_exceeded_details(e))
            .or_else(|| wal_backpressure_details(e))
            .or_else(|| read_only_replica_details(e));
        // A string-interner capacity exhaustion (configurable interner cap) gets
        // an actionable message naming the knob and the restart requirement, so a
        // caller/LLM can resolve it without parsing the raw Display text.
        let message = interner_capacity_message(e).unwrap_or_else(|| e.to_string());
        Self {
            code,
            message,
            retriable,
            details,
        }
    }
}

/// Map an internal error to `(code, retriable)`.
///
/// The table is in [`Error::classify`]. The HTTP query path and the Python SDK
/// use it too (Issue #3899).
fn classify_db_error(e: &Error) -> (McpErrorCode, bool) {
    let (code, retriable) = e.classify();
    (code.into(), retriable)
}

impl From<ErrorCode> for McpErrorCode {
    fn from(code: ErrorCode) -> Self {
        match code {
            ErrorCode::NotFound => Self::NotFound,
            ErrorCode::InvalidArgument => Self::InvalidArgument,
            ErrorCode::ConstraintViolation => Self::ConstraintViolation,
            ErrorCode::FailedPrecondition => Self::FailedPrecondition,
            ErrorCode::Conflict => Self::Conflict,
            ErrorCode::Unavailable => Self::Unavailable,
            ErrorCode::ResourceExhausted => Self::ResourceExhausted,
            ErrorCode::Internal => Self::Internal,
        }
    }
}

/// Structured `details` for a tenant quota breach (Issue #3365):
/// `{tenant, dimension, current, limit}`. Returns `None` for every other error.
fn tenant_quota_details(e: &Error) -> Option<serde_json::Value> {
    if let Error::Tenant(crate::core::tenant::TenantError::QuotaExceeded {
        tenant,
        dimension,
        current,
        limit,
    }) = e
    {
        Some(serde_json::json!({
            "tenant": tenant,
            "dimension": dimension.as_str(),
            "current": current,
            "limit": limit,
        }))
    } else {
        None
    }
}

/// Structured `details` for a per-principal changefeed quota breach (Issue
/// #3678): `{principal, current, limit}`. Shared by the MCP and HTTP surfaces so
/// both render byte-identical metadata under `error.details`. Returns `None` for
/// every other error.
fn principal_quota_details(e: &Error) -> Option<serde_json::Value> {
    if let Error::Storage(StorageError::PrincipalQuotaExceeded {
        principal,
        current,
        limit,
    }) = e
    {
        Some(serde_json::json!({
            "principal": principal,
            "current": current,
            "limit": limit,
        }))
    } else {
        None
    }
}

/// Structured `details` for a WAL backpressure timeout (Issue #3800):
/// `{stripe, waited_ms, bound_ms, batch_len, entries_placed, ring_capacity,
/// drainer}`. The HTTP surface uses the same builder. Returns `None` for every
/// other error.
fn wal_backpressure_details(e: &Error) -> Option<serde_json::Value> {
    if let Error::Storage(StorageError::WalBackpressureTimeout(t)) = e {
        Some(t.structured_details())
    } else {
        None
    }
}

/// Structured `details` for a read-only-replica write rejection (Issue
/// #3355): `{node_role: "replica", reason: "read_only_replica"}`. Shared by
/// the MCP and HTTP surfaces so both render byte-identical metadata under
/// `error.details`. This is the leak-through path (a db error surfacing
/// through a handler that classifies via [`McpError::from_db_error`] instead
/// of the dedicated dispatch-seam check in `dispatch_tool`); it carries the
/// same details either way. Returns `None` for every other error.
fn read_only_replica_details(e: &Error) -> Option<serde_json::Value> {
    if matches!(e, Error::Transaction(TransactionError::ReadOnlyReplica)) {
        Some(serde_json::json!({
            "node_role": "replica",
            "reason": "read_only_replica",
        }))
    } else {
        None
    }
}

/// Structured `details` for a storage capacity exhaustion (configurable
/// interner cap): `{resource, current, limit}`. Shared by the MCP and HTTP
/// surfaces so both render byte-identical metadata under `error.details`.
/// Returns `None` for every other error.
fn capacity_exceeded_details(e: &Error) -> Option<serde_json::Value> {
    if let Error::Storage(StorageError::CapacityExceeded {
        resource,
        current,
        limit,
    }) = e
    {
        Some(serde_json::json!({
            "resource": resource,
            "current": current,
            "limit": limit,
        }))
    } else {
        None
    }
}

/// Actionable replacement message for a **string-interner** capacity exhaustion
/// (configurable interner cap). Names the `persistence.max_interned_strings`
/// knob and the restart requirement. Returns `None` for any other error
/// (including non-interner `CapacityExceeded` resources), preserving their
/// Display text.
fn interner_capacity_message(e: &Error) -> Option<String> {
    if let Error::Storage(StorageError::CapacityExceeded {
        resource,
        current,
        limit,
    }) = e
        && resource.contains("interner")
    {
        return Some(format!(
            "String interner at capacity ({current}/{limit}). Raise \
             `persistence.max_interned_strings` above {limit} and restart to intern more \
             unique strings. No data is lost — the WAL is the source of truth."
        ));
    }
    None
}

/// Structured `details` for a namespace error (Issue #3349). An unknown
/// namespace (`NOT_FOUND`) and a malformed / empty scope (`INVALID_ARGUMENT`)
/// both carry the offending `namespace` value so a caller can self-correct
/// without substring-parsing the message; the `InvalidName` case also carries
/// the validation `reason`. Shared by the MCP and HTTP surfaces so both render
/// byte-identical metadata under `error.details`. Returns `None` for every
/// other error.
fn namespace_details(e: &Error) -> Option<serde_json::Value> {
    use crate::core::namespace::NamespaceError;
    match e {
        Error::Namespace(NamespaceError::NotFound { namespace }) => {
            Some(serde_json::json!({ "namespace": namespace }))
        }
        Error::Namespace(NamespaceError::InvalidName { name, reason }) => {
            Some(serde_json::json!({ "namespace": name, "reason": reason }))
        }
        _ => None,
    }
}

/// Map a `query` tool error `kind` (Issue #3213) to `(code, retriable)`.
///
/// The query tool keeps its own `kind` field verbatim (its published
/// contract); `code`/`retriable` are added additively so the tool also
/// satisfies the uniform #3234 contract. Every kind is a caller-fixable
/// request problem except `language_unavailable` (a build/deployment
/// precondition) and `runtime_error` (engine-side, classified from the
/// underlying error where available).
pub(crate) fn query_kind_classification(kind: &str) -> (McpErrorCode, bool) {
    match kind {
        "invalid_request"
        | "read_only_violation"
        | "parse_error"
        | "unsupported_construct"
        | "invalid_params" => (McpErrorCode::InvalidArgument, false),
        "language_unavailable" => (McpErrorCode::FailedPrecondition, false),
        "runtime_error" => (McpErrorCode::Internal, false),
        // Fail-safe: a future kind added without updating this mapping is
        // reported as INTERNAL (non-retriable) rather than silently blamed
        // on the caller as INVALID_ARGUMENT.
        _ => (McpErrorCode::Internal, false),
    }
}

#[cfg(test)]
mod tests;
