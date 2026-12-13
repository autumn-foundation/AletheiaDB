//! HTTP error type for AletheiaDB JSON API.
//!
//! Provides a single error enum with `IntoResponse` so handlers return
//! `Result<Json<ApiResponse>, AletheiaHttpError>` and get the right status
//! code + JSON error body for free.

use crate::auth::{AccessClass, Role};
use crate::http::config::{LimitDimension, LimitOverrideError};
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

/// A per-query resource limit was exceeded at the HTTP layer (Issue #3368).
///
/// Carries enough structure to render the `{code, retriable, details}` body:
/// the [`LimitDimension`], the effective `limit`, (for the byte/row caps) how
/// much was `consumed`, and whether a retry could usefully succeed. The HTTP
/// status is derived from the dimension:
///
/// - [`LimitDimension::WallClockTimeout`] → `429`
/// - [`LimitDimension::ResultBytes`] / [`LimitDimension::ResultRows`] → `413`
///
/// The [`retriable`](Self::retriable) flag is carried explicitly rather than
/// derived from the dimension: a wall-clock timeout is transient and normally
/// `retriable: true`, **but** a timeout on a *write*-class operation is
/// `retriable: false` — the write may already have committed on the blocking
/// pool, so a naive retry would duplicate it (Issue #3368 review). Result-row
/// and result-byte caps are always `retriable: false`, and (post-review) only
/// ever apply to read-class operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceLimitExceeded {
    /// Which dimension's cap was hit.
    pub dimension: LimitDimension,
    /// The effective limit that was exceeded (ms for timeout, else count/bytes).
    pub limit: u64,
    /// How much was consumed, when known (row count / byte size).
    pub consumed: Option<u64>,
    /// Whether a retry could usefully succeed. `true` only for a read-class
    /// wall-clock timeout; `false` for a write-class timeout and for every
    /// row/byte cap.
    pub retriable: bool,
}

impl std::fmt::Display for ResourceLimitExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.dimension {
            LimitDimension::WallClockTimeout => {
                write!(
                    f,
                    "query exceeded the wall-clock timeout of {} ms",
                    self.limit
                )
            }
            LimitDimension::ResultRows => match self.consumed {
                Some(c) => write!(
                    f,
                    "query result exceeded the row limit of {} (produced {})",
                    self.limit, c
                ),
                None => write!(f, "query result exceeded the row limit of {}", self.limit),
            },
            LimitDimension::ResultBytes => match self.consumed {
                Some(c) => write!(
                    f,
                    "query response exceeded the byte limit of {} (serialized {})",
                    self.limit, c
                ),
                None => write!(
                    f,
                    "query response exceeded the byte limit of {} bytes",
                    self.limit
                ),
            },
        }
    }
}

/// Errors raised by AletheiaDB's HTTP handlers.
#[derive(Debug, thiserror::Error)]
pub enum AletheiaHttpError {
    /// Request validation failed (bad IDs, pagination overflow, malformed input).
    #[error("{0}")]
    BadRequest(String),

    /// A resource lookup that the client reasonably expected to exist failed.
    #[error("{0}")]
    NotFound(String),

    /// Query syntax / parse errors surfaced from the AQL parser.
    #[error("{0}")]
    QueryParse(String),

    /// Any unexpected backend or serialization failure.
    #[error("{0}")]
    Internal(String),

    /// Shared application state was not installed at startup.
    ///
    /// Treated as HTTP 500 — this is a boot-time invariant; reaching it in a
    /// running server indicates the app was built incorrectly.
    #[error("application state not installed")]
    StateMissing,

    /// Authentication failed (missing/malformed/unknown/revoked credential).
    ///
    /// Deliberately a unit variant: every authentication failure produces a
    /// byte-identical 401 body so callers can't distinguish "no such key"
    /// from "revoked key", and the presented credential is never echoed.
    #[error("authentication required")]
    Unauthorized,

    /// The authenticated principal's role does not allow this operation.
    ///
    /// Carries the operation's required [`AccessClass`] and the principal's
    /// [`Role`] so the error body can surface a structured
    /// `details: {required_class, principal_role}` block (matching the MCP
    /// surface, Issue #3234). The `Display` free text is byte-identical to the
    /// legacy `"role '{role}' does not permit {class} access"` message.
    #[error("role '{principal_role}' does not permit {required_class} access")]
    PermissionDenied {
        /// The access class the operation required.
        required_class: AccessClass,
        /// The authenticated principal's role.
        principal_role: Role,
    },

    /// A per-query resource limit (timeout / rows / bytes) was exceeded
    /// (Issue #3368). Renders `429` (timeout) or `413` (rows/bytes).
    #[error("{0}")]
    ResourceLimitExceeded(ResourceLimitExceeded),

    /// A per-call limit override exceeded the operator ceiling (Issue #3368).
    /// Renders `422 INVALID_ARGUMENT`.
    #[error(
        "limit override for '{}' ({}) exceeds the maximum allowed ({})",
        .0.dimension.as_str(), .0.requested, .0.ceiling
    )]
    InvalidLimitOverride(LimitOverrideError),

    /// The bounded in-flight-query worker pool is full (Issue #3368 DoS guard):
    /// a new *timed* `/query` was rejected instead of spawning yet another
    /// detached, non-cancellable worker. Renders `503 UNAVAILABLE`, `retriable:
    /// true` — the caller should back off and retry once load subsides. Carries
    /// the configured `cap` so the caller can see the operative limit.
    #[error(
        "server is at its cap of {cap} concurrently executing timed queries; retry with backoff"
    )]
    InFlightCapacityExceeded {
        /// The configured `max_in_flight_queries` cap that was reached.
        cap: usize,
    },

    /// A per-principal changefeed subscription quota was exceeded (Issue #3678).
    /// Renders `429 RESOURCE_EXHAUSTED`, `retriable: true`, with
    /// `details {principal, current, limit}` — byte-shape-identical to the MCP
    /// surface's classification of [`StorageError::PrincipalQuotaExceeded`].
    #[error(
        "principal '{principal}' has reached its changefeed subscription quota (current={current}, limit={limit})"
    )]
    PrincipalQuotaExceeded {
        /// The principal id whose quota was exceeded.
        principal: String,
        /// The principal's current live-subscription count.
        current: usize,
        /// The principal's configured maximum.
        limit: usize,
    },

    /// A db-layer error pre-classified into the unified #3234 envelope, so the
    /// HTTP body carries the same `code`/`retriable`/`details` as the MCP
    /// surface. Built via [`Self::from_db_error`], which classifies the
    /// schema-constraint (Issue #3378), uniqueness, and transaction
    /// conflict/precondition classes; every other db error keeps its prior HTTP
    /// mapping (a 400 `BadRequest`).
    #[error("{message}")]
    Structured {
        /// The #3234 code string (e.g. `CONSTRAINT_VIOLATION`,
        /// `FAILED_PRECONDITION`, `CONFLICT`, `UNAVAILABLE`).
        code: &'static str,
        /// HTTP status derived from the code (`409` / `412` / `503` / …).
        status: StatusCode,
        /// Whether a fresh attempt could usefully succeed. `true` only for the
        /// transient conflict / clock-skew classes; `false` for the caller-fault
        /// constraint / precondition classes.
        retriable: bool,
        /// Free-text message: the db error's `Display` (preserved verbatim).
        message: String,
        /// Structured, machine-readable metadata (shared with the MCP surface).
        details: Option<Value>,
    },
}

impl AletheiaHttpError {
    /// A `FAILED_PRECONDITION` (412) error for a write-class request rejected
    /// because the node is a read-only replica (Issue #3355). Non-retriable
    /// (the identical request against this node can never succeed; the
    /// caller must redirect to the primary). Carries the same
    /// `{node_role: "replica", reason: "read_only_replica"}` details as the
    /// MCP surface's equivalent error, so both surfaces render
    /// byte-identical bodies. Public so the autumn-web server's auth
    /// extractor renders the same body.
    #[must_use]
    pub fn read_only_replica() -> Self {
        Self::Structured {
            code: "FAILED_PRECONDITION",
            status: StatusCode::PRECONDITION_FAILED,
            retriable: false,
            message: "write rejected: this node is a read-only replica; writes must go to the \
                      primary"
                .to_string(),
            details: Some(json!({
                "node_role": "replica",
                "reason": "read_only_replica",
            })),
        }
    }

    /// Classify a db-layer [`Error`](crate::core::error::Error) surfaced from a
    /// write handler into the HTTP error envelope, using the same #3234 code
    /// vocabulary as the MCP surface (`src/mcp/error.rs`).
    ///
    /// Three classes are pre-classified into [`Self::Structured`] so the
    /// response carries the same `code`/`retriable`/`details` as the MCP
    /// surface:
    ///
    /// - **Constraint violations** (Issue #3378 + uniqueness): a
    ///   type/required-key/unique violation is a declared constraint rejecting
    ///   *this* write → `CONSTRAINT_VIOLATION` (`409`); a non-conforming enable
    ///   or a pre-existing duplicate is a state problem the caller must fix
    ///   first → `FAILED_PRECONDITION` (`412`). All non-retriable.
    /// - **Transaction conflicts / preconditions**: a serialization failure /
    ///   write conflict / abort is transient → `CONFLICT` (`409`, retriable); a
    ///   validation failure (e.g. the #3416 concurrent-orphan guard), invalid
    ///   state, already-committed, or lost CAS is a caller-fault precondition →
    ///   `FAILED_PRECONDITION` (`412`, non-retriable); clock skew heals on its
    ///   own → `UNAVAILABLE` (`503`, retriable).
    ///
    /// Everything else preserves the prior write-path mapping (`400 BadRequest`
    /// with the free-text message) — critically, this keeps genuinely bad input
    /// (a malformed property map wrapped as [`Error::Other`], an invalid id) at
    /// `400`, so extending the classifier never over-broadens a real
    /// bad-request into a constraint or internal error.
    ///
    /// [`Error::Other`]: crate::core::error::Error::Other
    #[must_use]
    pub(crate) fn from_db_error(e: &crate::core::error::Error) -> Self {
        use crate::core::error::ConstraintError as CE;
        use crate::core::error::Error as E;
        use crate::core::error::TransactionError as TE;

        // --- Constraint violations (Issue #3378 schema + uniqueness). ---
        if let Some(ce) = e.as_constraint() {
            return match ce {
                // A declared type/required-key violation rejects *this* write.
                CE::TypeViolation { .. } | CE::MissingRequiredKey { .. } => Self::Structured {
                    code: "CONSTRAINT_VIOLATION",
                    status: StatusCode::CONFLICT,
                    retriable: false,
                    message: e.to_string(),
                    details: ce.structured_details(),
                },
                // A uniqueness violation is likewise CONSTRAINT_VIOLATION. Its
                // `structured_details()` is `None`, so build the machine-readable
                // metadata here, mirroring the MCP surface's `db_error` call site
                // (`label`/`property`/`value`/`existing_node_id`).
                CE::UniqueViolation {
                    label,
                    property,
                    value,
                    existing_node_id,
                } => Self::Structured {
                    code: "CONSTRAINT_VIOLATION",
                    status: StatusCode::CONFLICT,
                    retriable: false,
                    message: e.to_string(),
                    details: Some(json!({
                        "label": label,
                        "property": property,
                        "value": value,
                        "existing_node_id": existing_node_id.as_u64(),
                    })),
                },
                // A non-conforming enable or a pre-existing duplicate is a state
                // problem the caller must fix first.
                CE::NonConformingOnEnable { .. } | CE::DuplicateOnEnable { .. } => {
                    Self::Structured {
                        code: "FAILED_PRECONDITION",
                        status: StatusCode::PRECONDITION_FAILED,
                        retriable: false,
                        message: e.to_string(),
                        // `None` for DuplicateOnEnable (no shared structured details).
                        details: ce.structured_details(),
                    }
                }
                // An unsupported key type in the *enable request itself* is a
                // genuine bad request, not a constraint rejecting a write.
                CE::UnsupportedKeyType { .. } => Self::BadRequest(e.to_string()),
            };
        }

        // --- Transaction conflicts / preconditions. The codes must agree with
        // `Error::classify` (src/core/error_code.rs). ---
        if let E::Transaction(te) = e {
            return match te {
                // Concurrency conflicts a fresh attempt can win.
                TE::SerializationFailure { .. } | TE::WriteConflict { .. } | TE::Aborted { .. } => {
                    Self::Structured {
                        code: "CONFLICT",
                        status: StatusCode::CONFLICT,
                        retriable: true,
                        message: e.to_string(),
                        details: None,
                    }
                }
                // Well-formed but forbidden by current state (e.g. the #3416
                // concurrent-orphan validation guard, a lost compare-and-set,
                // or a fenced claim rejected for a too-low fence): retrying the
                // identical call cannot succeed.
                TE::ValidationFailed { .. }
                | TE::InvalidState { .. }
                | TE::AlreadyCommitted { .. }
                | TE::CasMismatch { .. }
                | TE::FenceTooLow { .. } => Self::Structured {
                    code: "FAILED_PRECONDITION",
                    status: StatusCode::PRECONDITION_FAILED,
                    retriable: false,
                    message: e.to_string(),
                    details: None,
                },
                // A clock-adjacent hiccup heals on its own at a later tick.
                TE::ClockSkew { .. } => Self::Structured {
                    code: "UNAVAILABLE",
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    retriable: true,
                    message: e.to_string(),
                    details: None,
                },
                // Genuine internal failures (commit/rollback/poisoned lock).
                TE::CommitFailed { .. } | TE::RollbackFailed { .. } | TE::LockPoisoned { .. } => {
                    Self::Internal(e.to_string())
                }
                // A write rejected because this node is a read-only replica
                // (Issue #3355). The `/query` handler's explicit pre-dispatch
                // check is the primary enforcement point; this arm is a
                // defensive leak-through mapping so any other path that
                // classifies via `from_db_error` renders the identical
                // structured body.
                TE::ReadOnlyReplica => Self::read_only_replica(),
            };
        }

        // --- Storage capacity exhaustion (configurable interner cap). ---
        // A string-interner capacity breach is well-formed input the system
        // refuses in its current state; retrying is futile until the operator
        // raises the cap and restarts → FAILED_PRECONDITION (412, non-retriable),
        // with the same actionable message + `{resource,current,limit}` details
        // the MCP surface emits (byte-shape-identical envelope).
        if let E::Storage(crate::core::error::StorageError::CapacityExceeded {
            resource,
            current,
            limit,
        }) = e
        {
            let message = if resource.contains("interner") {
                format!(
                    "String interner at capacity ({current}/{limit}). Raise \
                     `persistence.max_interned_strings` above {limit} and restart to intern more \
                     unique strings. No data is lost — the WAL is the source of truth."
                )
            } else {
                e.to_string()
            };
            return Self::Structured {
                code: "FAILED_PRECONDITION",
                status: StatusCode::PRECONDITION_FAILED,
                retriable: false,
                message,
                details: Some(json!({
                    "resource": resource,
                    "current": current,
                    "limit": limit,
                })),
            };
        }

        // --- WAL backpressure timeout (Issue #3800). ---
        // Mirrors the MCP classifier: transient backpressure is 503
        // UNAVAILABLE (retriable); with a flusher that is down it is 500
        // INTERNAL (not retriable). Same details.
        if let E::Storage(crate::core::error::StorageError::WalBackpressureTimeout(t)) = e {
            let (code, status, retriable) = if t.is_transient() {
                ("UNAVAILABLE", StatusCode::SERVICE_UNAVAILABLE, true)
            } else {
                ("INTERNAL", StatusCode::INTERNAL_SERVER_ERROR, false)
            };
            return Self::Structured {
                code,
                status,
                retriable,
                message: e.to_string(),
                details: Some(t.structured_details()),
            };
        }

        // --- Pre-v13 WAL tail refused on open (Issue #3746). ---
        // A 0.1.x data directory with an unreplayed pre-v13 WAL tail is refused
        // on open: it is a caller precondition failure (drain/checkpoint the WAL
        // on the old version before upgrading), not malformed input. Retrying the
        // same open is futile → FAILED_PRECONDITION (412, non-retriable), mirroring
        // the MCP surface's classification (byte-shape-identical envelope) instead
        // of the fallthrough 400 BadRequest below.
        if let E::Storage(crate::core::error::StorageError::PreV13WalTailRequiresMigration {
            ..
        }) = e
        {
            return Self::Structured {
                code: "FAILED_PRECONDITION",
                status: StatusCode::PRECONDITION_FAILED,
                retriable: false,
                message: e.to_string(),
                details: None,
            };
        }

        // --- Tenant lifecycle / quota errors (Issue #3365). ---
        // The codes must agree with `Error::classify` (src/core/error_code.rs),
        // so both surfaces render a byte-shape-identical envelope: a malformed id is 400 INVALID_ARGUMENT,
        // an unknown tenant is 404 NOT_FOUND, a duplicate create is 409 CONFLICT,
        // and a quota breach is 429 RESOURCE_EXHAUSTED (non-retriable — a capacity
        // limit heals only by freeing data or raising the quota).
        if let E::Tenant(te) = e {
            use crate::core::tenant::TenantError as TenE;
            return match te {
                TenE::InvalidId { .. } => Self::Structured {
                    code: "INVALID_ARGUMENT",
                    status: StatusCode::BAD_REQUEST,
                    retriable: false,
                    message: e.to_string(),
                    details: None,
                },
                TenE::NotFound { id } => Self::Structured {
                    code: "NOT_FOUND",
                    status: StatusCode::NOT_FOUND,
                    retriable: false,
                    message: e.to_string(),
                    details: Some(json!({ "tenant": id })),
                },
                TenE::AlreadyExists { id } => Self::Structured {
                    code: "CONFLICT",
                    status: StatusCode::CONFLICT,
                    retriable: false,
                    message: e.to_string(),
                    details: Some(json!({ "tenant": id })),
                },
                TenE::QuotaExceeded {
                    tenant,
                    dimension,
                    current,
                    limit,
                } => Self::Structured {
                    code: "RESOURCE_EXHAUSTED",
                    status: StatusCode::TOO_MANY_REQUESTS,
                    retriable: false,
                    message: e.to_string(),
                    details: Some(json!({
                        "tenant": tenant,
                        "dimension": dimension.as_str(),
                        "current": current,
                        "limit": limit,
                    })),
                },
            };
        }

        // A bad property value (Issue #3978) gets the same message and details as on MCP.
        if let E::Storage(se @ crate::core::error::StorageError::InvalidProperty { key, .. }) = e {
            return Self::Structured {
                code: "INVALID_ARGUMENT",
                status: StatusCode::BAD_REQUEST,
                retriable: false,
                message: se.to_string(),
                details: Some(json!({ "field": "properties", "key": key })),
            };
        }

        // Every other db error keeps the prior write-path mapping (400
        // BadRequest), preserving the contract that genuine bad input stays 400.
        Self::BadRequest(e.to_string())
    }

    /// Classify an error from the query engine (Issue #3899).
    ///
    /// The AQL handlers and `find_node` use this function. It calls
    /// [`Self::from_db_error`] first. That function returns `400` for all
    /// other errors. A `400` is correct for bad write input. It is not correct
    /// for a query error. This function replaces that `400` with the code from
    /// [`Error::classify`](crate::core::error::Error::classify).
    #[must_use]
    pub(crate) fn from_query_error(e: &crate::core::error::Error) -> Self {
        let message = match Self::from_db_error(e) {
            Self::BadRequest(message) => message,
            mapped => return mapped,
        };
        let (code, retriable) = e.classify();
        Self::Structured {
            code: code.as_str(),
            status: query_error_status(e, code),
            retriable,
            message,
            details: query_error_details(e),
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::BadRequest(_) | Self::QueryParse(_) => StatusCode::BAD_REQUEST,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Internal(_) | Self::StateMissing => StatusCode::INTERNAL_SERVER_ERROR,
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::PermissionDenied { .. } => StatusCode::FORBIDDEN,
            Self::InvalidLimitOverride(_) => StatusCode::UNPROCESSABLE_ENTITY,
            // A pre-classified db error carries its own status (409 / 412 / 503).
            Self::Structured { status, .. } => *status,
            // Transient overload → 503 Service Unavailable (retriable).
            Self::InFlightCapacityExceeded { .. } => StatusCode::SERVICE_UNAVAILABLE,
            // A per-principal quota breach → 429 Too Many Requests (retriable).
            Self::PrincipalQuotaExceeded { .. } => StatusCode::TOO_MANY_REQUESTS,
            Self::ResourceLimitExceeded(e) => match e.dimension {
                // Timeout is transient → 429 Too Many Requests.
                LimitDimension::WallClockTimeout => StatusCode::TOO_MANY_REQUESTS,
                // Result too large → 413 Payload Too Large.
                LimitDimension::ResultRows | LimitDimension::ResultBytes => {
                    StatusCode::PAYLOAD_TOO_LARGE
                }
            },
        }
    }

    /// Whether a caller may usefully retry. `true` only for transient failure
    /// classes: a read-class wall-clock timeout (carried on the
    /// [`ResourceLimitExceeded`] itself) and a full in-flight worker pool
    /// (transient overload). A write-class timeout is not retriable (a
    /// committed write must not be duplicated), and every caller-fault class
    /// (bad-request, not-found, auth, override, row/byte caps) is `false`.
    ///
    /// Mirrors the MCP surface's explicit per-error classification (Issue
    /// #3234): the nested error envelope always carries a concrete `retriable`
    /// boolean.
    fn retriable(&self) -> bool {
        match self {
            Self::ResourceLimitExceeded(e) => e.retriable,
            // Transient overload: backing off and retrying can succeed.
            Self::InFlightCapacityExceeded { .. } => true,
            // A fairness quota: another of this principal's subscriptions may
            // drop, so a backed-off retry can succeed (Issue #3678).
            Self::PrincipalQuotaExceeded { .. } => true,
            // A pre-classified db error carries its own retriability (true only
            // for the transient conflict / clock-skew classes).
            Self::Structured { retriable, .. } => *retriable,
            _ => false,
        }
    }

    /// Structured, per-code metadata (additive; Issue #3368 and, for
    /// `PermissionDenied`, Issue #3234). Rendered under `error.details`.
    fn details(&self) -> Option<Value> {
        match self {
            // A role denial names the required class and the principal's role,
            // mirroring the MCP-surface 403 details (Issue #3234).
            Self::PermissionDenied {
                required_class,
                principal_role,
            } => Some(json!({
                "required_class": required_class.to_string(),
                "principal_role": principal_role.to_string(),
            })),
            Self::ResourceLimitExceeded(e) => {
                let mut d = json!({
                    "dimension": e.dimension.as_str(),
                });
                match e.dimension {
                    LimitDimension::WallClockTimeout => {
                        d["limit_ms"] = json!(e.limit);
                    }
                    LimitDimension::ResultRows | LimitDimension::ResultBytes => {
                        d["limit"] = json!(e.limit);
                        if let Some(c) = e.consumed {
                            d["consumed"] = json!(c);
                        }
                    }
                }
                Some(d)
            }
            Self::InvalidLimitOverride(e) => Some(json!({
                "dimension": e.dimension.as_str(),
                "requested": e.requested,
                "ceiling": e.ceiling,
            })),
            Self::InFlightCapacityExceeded { cap } => Some(json!({
                "reason": "in_flight_query_cap",
                "max_in_flight_queries": cap,
            })),
            Self::PrincipalQuotaExceeded {
                principal,
                current,
                limit,
            } => Some(json!({
                "principal": principal,
                "current": current,
                "limit": limit,
            })),
            // A pre-classified db error forwards its structured details (shared
            // with the MCP surface), so the HTTP body is byte-shape-identical.
            Self::Structured { details, .. } => details.clone(),
            _ => None,
        }
    }

    /// Stable machine-readable code for *every* variant, using the Issue #3234
    /// vocabulary. Rendered as `error.code` in the response body (unified with
    /// the MCP surface) and stamped as `aletheiadb.error.code` onto the trace
    /// span (Issue #3376).
    #[must_use]
    pub(crate) fn code_str(&self) -> &'static str {
        match self {
            Self::BadRequest(_) | Self::QueryParse(_) | Self::InvalidLimitOverride(_) => {
                "INVALID_ARGUMENT"
            }
            Self::NotFound(_) => "NOT_FOUND",
            Self::Internal(_) | Self::StateMissing => "INTERNAL",
            Self::Unauthorized => "UNAUTHENTICATED",
            Self::PermissionDenied { .. } => "PERMISSION_DENIED",
            Self::ResourceLimitExceeded(_) => "RESOURCE_EXHAUSTED",
            Self::PrincipalQuotaExceeded { .. } => "RESOURCE_EXHAUSTED",
            Self::InFlightCapacityExceeded { .. } => "UNAVAILABLE",
            // The #3234 code was fixed when the variant was classified.
            Self::Structured { code, .. } => code,
        }
    }

    /// Convert to a response with the unified nested error envelope (Issue
    /// #3234): `{"error": {"code", "message", "retriable", "details"?}}`,
    /// byte-shape-identical to the MCP surface. The active trace id (Issue
    /// #3376) is carried additively as a **top-level** `trace_id` sibling of
    /// `error` (the SDK reads it top-level) and as an `x-trace-id` header when
    /// one is available, so a failing call can be looked up in the trace
    /// backend directly.
    #[must_use]
    pub(crate) fn into_response_with_trace(self, trace_id: Option<String>) -> Response {
        let status = self.status();
        // Build the nested `error` object, mirroring `McpError::to_json`'s
        // field order: code, message, retriable, then optional details.
        let mut error_obj = serde_json::Map::new();
        error_obj.insert("code".to_string(), json!(self.code_str()));
        error_obj.insert("message".to_string(), json!(self.to_string()));
        error_obj.insert("retriable".to_string(), json!(self.retriable()));
        if let Some(details) = self.details() {
            error_obj.insert("details".to_string(), details);
        }
        let mut body = json!({ "error": Value::Object(error_obj) });
        // Additively carry the active trace id (Issue #3376) as a *top-level*
        // `trace_id` field (sibling of `error`, not nested) so a failing call
        // can be correlated in the trace backend and the SDK can read it.
        if let (Some(map), Some(tid)) = (body.as_object_mut(), trace_id.as_deref()) {
            map.insert("trace_id".to_string(), json!(tid));
        }
        let mut response = (status, Json(body)).into_response();
        if matches!(self, Self::Unauthorized) {
            response.headers_mut().insert(
                axum::http::header::WWW_AUTHENTICATE,
                axum::http::HeaderValue::from_static("Bearer"),
            );
        }
        // Additively surface the trace id as an `x-trace-id` response header
        // (Issue #3376) so limit errors (429/413/422) are correlatable too.
        if let Some(tid) = trace_id.and_then(|t| axum::http::HeaderValue::from_str(&t).ok()) {
            response
                .headers_mut()
                .insert(axum::http::HeaderName::from_static("x-trace-id"), tid);
        }
        // A transient overload — a wall-clock timeout (429) or a full in-flight
        // worker pool (503) — hints clients to back off briefly before retrying
        // (Issue #3368). Fixed conservative 1 s.
        if matches!(
            &self,
            Self::ResourceLimitExceeded(e) if e.dimension == LimitDimension::WallClockTimeout
        ) || matches!(
            &self,
            Self::InFlightCapacityExceeded { .. } | Self::PrincipalQuotaExceeded { .. }
        ) || matches!(
            // A transient 503: clock skew or WAL backpressure (Issue #3800),
            // or a retriable engine limit (Issue #3899).
            &self,
            Self::Structured {
                code: "UNAVAILABLE" | "RESOURCE_EXHAUSTED",
                retriable: true,
                ..
            }
        ) {
            response.headers_mut().insert(
                axum::http::header::RETRY_AFTER,
                axum::http::HeaderValue::from_static("1"),
            );
        }
        response
    }
}

/// The HTTP status for a query-engine error that has no dedicated variant.
///
/// An engine resource limit uses the same statuses as the HTTP limits: `429`
/// for the wall-clock limit, `413` for a size limit.
fn query_error_status(
    e: &crate::core::error::Error,
    code: crate::core::error_code::ErrorCode,
) -> StatusCode {
    use crate::core::error::{Error, QueryError};
    use crate::core::error_code::ErrorCode;
    match code {
        ErrorCode::ResourceExhausted => match e {
            Error::Query(QueryError::ResourceExhausted { dimension, .. })
                if *dimension != LimitDimension::WallClockTimeout.as_str() =>
            {
                StatusCode::PAYLOAD_TOO_LARGE
            }
            _ => StatusCode::TOO_MANY_REQUESTS,
        },
        ErrorCode::NotFound => StatusCode::NOT_FOUND,
        ErrorCode::InvalidArgument => StatusCode::BAD_REQUEST,
        ErrorCode::ConstraintViolation | ErrorCode::Conflict => StatusCode::CONFLICT,
        ErrorCode::FailedPrecondition => StatusCode::PRECONDITION_FAILED,
        ErrorCode::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// The `details` that MCP also sends for a query-engine error. The shape is the
/// same as on MCP.
fn query_error_details(e: &crate::core::error::Error) -> Option<Value> {
    use crate::core::error::{Error, QueryError};
    use crate::core::namespace::NamespaceError;
    match e {
        Error::Query(QueryError::ResourceExhausted {
            dimension,
            limit,
            consumed,
            ..
        }) => Some(json!({
            "dimension": dimension,
            "limit": limit,
            "consumed": consumed,
        })),
        Error::Namespace(NamespaceError::NotFound { namespace }) => {
            Some(json!({ "namespace": namespace }))
        }
        Error::Namespace(NamespaceError::InvalidName { name, reason }) => {
            Some(json!({ "namespace": name, "reason": reason }))
        }
        _ => None,
    }
}

impl IntoResponse for AletheiaHttpError {
    fn into_response(self) -> Response {
        // Auto-conversion path (extractor rejections, `?` in handlers not
        // wrapped in a root span): include a trace id if one happens to be
        // active on this thread.
        let trace_id = crate::http::trace::active_trace_id();
        self.into_response_with_trace(trace_id)
    }
}

#[cfg(test)]
mod tests;
