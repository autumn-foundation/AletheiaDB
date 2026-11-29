//! Error types for AletheiaDB.
//!
//! This module defines all error types that can occur during database operations.
//! Errors are organized by category for clarity.

use crate::core::id::{EdgeId, NodeId, VersionId};
use crate::core::temporal::Timestamp;
use std::fmt;
use std::io;
use thiserror::Error;

/// Result type alias using AletheiaDB's Error type.
pub type Result<T> = std::result::Result<T, Error>;

/// Extension methods for [`Result`] values using AletheiaDB's error type.
pub trait ResultExt<T> {
    /// Record an error metric (if this is `Err`) and return the original result.
    fn record_error_metric(self) -> Self;
}

impl<T> ResultExt<T> for Result<T> {
    #[inline]
    fn record_error_metric(self) -> Self {
        if let Err(ref err) = self {
            err.record_metric();
        }
        self
    }
}

/// Main error type for all AletheiaDB operations.
#[derive(Debug, Error)]
pub enum Error {
    /// Storage-related errors.
    #[error("Storage error: {0}")]
    Storage(StorageError),
    /// Temporal constraint violations.
    #[error("Temporal error: {0}")]
    Temporal(TemporalError),
    /// Provenance bundle validation errors.
    #[error("Provenance error: {0}")]
    Provenance(crate::core::provenance::ProvenanceError),
    /// Derivation-lineage validation errors (Issue #3371).
    #[error("Lineage error: {0}")]
    Lineage(crate::core::lineage::LineageError),
    /// Namespace validation / registry errors (Issue #3349).
    #[error("Namespace error: {0}")]
    Namespace(crate::core::namespace::NamespaceError),
    /// Multi-tenant lifecycle / quota errors (Issue #3365).
    #[error("Tenant error: {0}")]
    Tenant(crate::core::tenant::TenantError),
    /// Query-related errors.
    #[error("Query error: {0}")]
    Query(QueryError),
    /// Transaction-related errors.
    #[error("Transaction error: {0}")]
    Transaction(TransactionError),
    /// Vector-related errors.
    #[error("Vector error: {0}")]
    Vector(VectorError),
    /// Uniqueness constraint violations.
    #[error("Constraint error: {0}")]
    Constraint(ConstraintError),
    /// I/O errors.
    #[error("I/O error: {0}")]
    Io(io::Error),
    /// Backup or restore errors.
    #[cfg(not(target_arch = "wasm32"))]
    #[error("Backup error: {0}")]
    Backup(crate::storage::backup::BackupError),
    /// Feature not yet implemented.
    #[error("Feature not implemented: {feature} ({reason})")]
    NotImplemented {
        /// The feature that is not implemented
        feature: String,
        /// Why it's not implemented (e.g., "Phase 4 feature")
        reason: String,
    },
    /// A precondition for the requested operation is not met — e.g. an opt-in
    /// feature is disabled (the provenance hash chain, Issue #3351). Distinct
    /// from [`Error::Other`] so callers can match on it programmatically; maps to
    /// the MCP `FAILED_PRECONDITION` structured code.
    #[error("{0}")]
    FailedPrecondition(String),
    /// Other errors.
    #[error("{0}")]
    Other(String),
}

impl Error {
    /// Record an error metric for this error's category.
    ///
    /// This is intentionally explicit and side-effect free for constructors and
    /// conversions. Callers should record at API boundaries when returning errors.
    #[inline]
    pub fn record_metric(&self) {
        #[cfg(feature = "observability")]
        {
            let category = match self {
                Error::Storage(_) => crate::observability::ErrorCategory::Storage,
                Error::Temporal(_) => crate::observability::ErrorCategory::Temporal,
                Error::Provenance(_) => crate::observability::ErrorCategory::Other,
                Error::Lineage(_) => crate::observability::ErrorCategory::Other,
                Error::Namespace(_) => crate::observability::ErrorCategory::Other,
                Error::Tenant(_) => crate::observability::ErrorCategory::Other,
                Error::Query(_) => crate::observability::ErrorCategory::Query,
                Error::Transaction(_) => crate::observability::ErrorCategory::Transaction,
                Error::Vector(_) => crate::observability::ErrorCategory::Vector,
                Error::Constraint(_) => crate::observability::ErrorCategory::Other,
                Error::Io(_) => crate::observability::ErrorCategory::Io,
                Error::Backup(_) => crate::observability::ErrorCategory::Other,
                Error::NotImplemented { .. } | Error::FailedPrecondition(_) | Error::Other(_) => {
                    crate::observability::ErrorCategory::Other
                }
            };
            crate::observability::record_error(category);
        }
    }

    /// Downcast to `ConstraintError` if this is a constraint violation.
    pub fn as_constraint(&self) -> Option<&ConstraintError> {
        if let Error::Constraint(e) = self {
            Some(e)
        } else {
            None
        }
    }

    /// Create a new error from a message.
    pub fn other<S: Into<String>>(msg: S) -> Self {
        Error::Other(msg.into())
    }

    /// Create a new NotImplemented error.
    pub fn not_implemented<S: Into<String>, R: Into<String>>(feature: S, reason: R) -> Self {
        Error::NotImplemented {
            feature: feature.into(),
            reason: reason.into(),
        }
    }
}

// Manual From impls are explicit to keep category conversions easy to audit.

impl From<StorageError> for Error {
    fn from(e: StorageError) -> Self {
        Error::Storage(e)
    }
}

impl From<TemporalError> for Error {
    fn from(e: TemporalError) -> Self {
        Error::Temporal(e)
    }
}

impl From<crate::core::provenance::ProvenanceError> for Error {
    fn from(e: crate::core::provenance::ProvenanceError) -> Self {
        Error::Provenance(e)
    }
}

impl From<crate::core::lineage::LineageError> for Error {
    fn from(e: crate::core::lineage::LineageError) -> Self {
        Error::Lineage(e)
    }
}

impl From<crate::core::namespace::NamespaceError> for Error {
    fn from(e: crate::core::namespace::NamespaceError) -> Self {
        Error::Namespace(e)
    }
}

impl From<crate::core::tenant::TenantError> for Error {
    fn from(e: crate::core::tenant::TenantError) -> Self {
        Error::Tenant(e)
    }
}

impl From<QueryError> for Error {
    fn from(e: QueryError) -> Self {
        Error::Query(e)
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl From<crate::storage::backup::BackupError> for Error {
    fn from(e: crate::storage::backup::BackupError) -> Self {
        Error::Backup(e)
    }
}

impl From<TransactionError> for Error {
    fn from(e: TransactionError) -> Self {
        Error::Transaction(e)
    }
}

impl From<VectorError> for Error {
    fn from(e: VectorError) -> Self {
        Error::Vector(e)
    }
}

impl From<ConstraintError> for Error {
    fn from(e: ConstraintError) -> Self {
        Error::Constraint(e)
    }
}

impl From<crate::config::ConfigError> for Error {
    fn from(e: crate::config::ConfigError) -> Self {
        Error::Other(e.to_string())
    }
}

#[cfg(feature = "sql")]
impl From<crate::sql::SqlError> for Error {
    fn from(e: crate::sql::SqlError) -> Self {
        let query_error = match e {
            crate::sql::SqlError::ParseError(message) => QueryError::SyntaxError { message },
            crate::sql::SqlError::UnsupportedFeature(feature) => {
                QueryError::UnsupportedFeature { feature }
            }
            crate::sql::SqlError::InvalidTable(table) => QueryError::InvalidParameter {
                parameter: "table".to_string(),
                reason: format!("invalid table '{}': expected 'nodes' or 'edges'", table),
            },
            crate::sql::SqlError::InvalidColumn(column) => QueryError::InvalidParameter {
                parameter: "column".to_string(),
                reason: format!("invalid column reference: {}", column),
            },
            crate::sql::SqlError::InvalidTemporalClause(clause) => QueryError::InvalidParameter {
                parameter: "temporal_clause".to_string(),
                reason: format!("invalid temporal clause: {}", clause),
            },
            crate::sql::SqlError::InvalidTimestamp(timestamp) => QueryError::InvalidParameter {
                parameter: "timestamp".to_string(),
                reason: format!("invalid timestamp: {}", timestamp),
            },
            crate::sql::SqlError::MissingClause(clause) => QueryError::InvalidParameter {
                parameter: "clause".to_string(),
                reason: format!("missing required clause: {}", clause),
            },
            crate::sql::SqlError::TypeError(actual) => QueryError::TypeMismatch {
                expected: "compatible SQL type".to_string(),
                actual,
            },
            crate::sql::SqlError::ParameterError(reason) => QueryError::InvalidParameter {
                parameter: "parameter".to_string(),
                reason,
            },
        };

        Error::Query(query_error)
    }
}

#[cfg(feature = "cypher")]
impl From<crate::cypher::CypherError> for Error {
    fn from(e: crate::cypher::CypherError) -> Self {
        let query_error = match e {
            crate::cypher::CypherError::LexError { message, .. } => {
                QueryError::SyntaxError { message }
            }
            crate::cypher::CypherError::ParseError { message, .. } => {
                QueryError::SyntaxError { message }
            }
            crate::cypher::CypherError::UnsupportedFeature(feature) => {
                QueryError::UnsupportedFeature { feature }
            }
            crate::cypher::CypherError::InvalidTemporalClause(clause) => {
                QueryError::InvalidParameter {
                    parameter: "temporal_clause".to_string(),
                    reason: format!("invalid temporal clause: {}", clause),
                }
            }
            crate::cypher::CypherError::InvalidTimestamp(timestamp) => {
                QueryError::InvalidParameter {
                    parameter: "timestamp".to_string(),
                    reason: format!("invalid timestamp: {}", timestamp),
                }
            }
            crate::cypher::CypherError::ParameterError(reason) => QueryError::InvalidParameter {
                parameter: "parameter".to_string(),
                reason,
            },
            crate::cypher::CypherError::SemanticError(message) => {
                QueryError::SyntaxError { message }
            }
        };
        Error::Query(query_error)
    }
}

/// Structured categories for persistence failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistenceErrorKind {
    /// Corrupted index data.
    Corrupted,
    /// String interner mismatch while restoring persisted state.
    InternerMismatch,
    /// Unsupported persisted manifest/index version.
    UnsupportedVersion,
    /// Required persisted index file is missing.
    MissingIndex,
    /// Invalid file magic bytes.
    InvalidMagic,
    /// Size-limit violation (DoS protection).
    SizeLimitExceeded,
    /// I/O failure while reading/writing persisted data.
    Io,
    /// Serialization/deserialization failure.
    Serialization,
    /// Unknown or unclassified persistence failure.
    Unknown,
}

impl std::fmt::Display for PersistenceErrorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self {
            PersistenceErrorKind::Corrupted => "corrupted",
            PersistenceErrorKind::InternerMismatch => "interner_mismatch",
            PersistenceErrorKind::UnsupportedVersion => "unsupported_version",
            PersistenceErrorKind::MissingIndex => "missing_index",
            PersistenceErrorKind::InvalidMagic => "invalid_magic",
            PersistenceErrorKind::SizeLimitExceeded => "size_limit_exceeded",
            PersistenceErrorKind::Io => "io",
            PersistenceErrorKind::Serialization => "serialization",
            PersistenceErrorKind::Unknown => "unknown",
        };
        write!(f, "{}", kind)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl From<&crate::storage::index_persistence::IndexPersistenceError> for PersistenceErrorKind {
    fn from(e: &crate::storage::index_persistence::IndexPersistenceError) -> Self {
        match e {
            crate::storage::index_persistence::IndexPersistenceError::Corrupted { .. } => {
                PersistenceErrorKind::Corrupted
            }
            crate::storage::index_persistence::IndexPersistenceError::InternerMismatch {
                ..
            } => PersistenceErrorKind::InternerMismatch,
            crate::storage::index_persistence::IndexPersistenceError::UnsupportedVersion {
                ..
            } => PersistenceErrorKind::UnsupportedVersion,
            crate::storage::index_persistence::IndexPersistenceError::MissingIndex { .. } => {
                PersistenceErrorKind::MissingIndex
            }
            crate::storage::index_persistence::IndexPersistenceError::InvalidMagic { .. } => {
                PersistenceErrorKind::InvalidMagic
            }
            crate::storage::index_persistence::IndexPersistenceError::SizeLimitExceeded {
                ..
            }
            | crate::storage::index_persistence::IndexPersistenceError::InternerCapacityExceeded {
                ..
            } => PersistenceErrorKind::SizeLimitExceeded,
            crate::storage::index_persistence::IndexPersistenceError::Io(_) => {
                PersistenceErrorKind::Io
            }
            crate::storage::index_persistence::IndexPersistenceError::Serialization(_) => {
                PersistenceErrorKind::Serialization
            }
        }
    }
}

/// The thread that drains a WAL stripe ring buffer (Issue #3800).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum WalDrainer {
    /// The background flush thread drains the ring (async modes). It can
    /// free slots while the append waits.
    BackgroundFlusher,
    /// The background flush thread drains the ring, but not during this
    /// append: a group-commit commit holds the membership lock across its
    /// append, and the flusher needs that lock to drain (Issue #3805). The
    /// commit waits for room before it takes the lock (Issue #3898). So this
    /// wait occurs only if a raw append fills the ring after that check.
    BlockedFlusher,
    /// The calling thread drains the ring (Synchronous mode). It drains only
    /// after its append returns.
    CallingThread,
}

impl WalDrainer {
    /// Stable `snake_case` name, as used in error `details`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BackgroundFlusher => "background_flusher",
            Self::BlockedFlusher => "blocked_flusher",
            Self::CallingThread => "calling_thread",
        }
    }

    /// Returns `true` if this drainer can free slots while an append waits.
    #[must_use]
    pub const fn drains_during_append(self) -> bool {
        matches!(self, Self::BackgroundFlusher)
    }
}

/// A WAL append stopped because a stripe ring buffer stayed full for the
/// `max_append_block_ms` bound (Issue #3800).
///
/// The entry that timed out is not in the WAL. A batch can leave a prefix of
/// `entries_placed` entries. A transaction batch is framed: its prefix has no
/// `CommitTx`, so recovery discards it, and a retry is safe. A raw, unframed
/// batch prefix is not discarded.
///
/// A batch larger than the ring, with a drainer that cannot drain during the
/// append, never gets here: it fails at once with
/// [`StorageError::CapacityExceeded`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WalBackpressureTimeout {
    /// The stripe whose ring buffer stayed full.
    pub stripe: usize,
    /// How long the append waited without progress, in milliseconds.
    pub waited_ms: u64,
    /// The configured bound (`max_append_block_ms`), in milliseconds.
    pub bound_ms: u64,
    /// The number of entries in the append call.
    pub batch_len: usize,
    /// The number of entries placed before the timeout.
    pub entries_placed: usize,
    /// The number of slots in the stripe ring buffer.
    pub ring_capacity: usize,
    /// The thread that drains the ring.
    pub drainer: WalDrainer,
    /// `false` if the WAL reported the background flusher unhealthy
    /// (`ConcurrentWalSystem::is_healthy`) when the timeout occurred.
    pub flusher_healthy: bool,
}

impl WalBackpressureTimeout {
    /// Returns `true` if a retry of the same call can succeed.
    ///
    /// The ring drains after the append returns, so a retry can succeed. An
    /// unhealthy flusher does not drain the ring, so a retry cannot succeed.
    #[must_use]
    pub const fn is_transient(&self) -> bool {
        self.flusher_healthy
    }

    /// Machine-readable `details` for the MCP and HTTP error envelopes.
    #[must_use]
    pub fn structured_details(&self) -> serde_json::Value {
        serde_json::json!({
            "stripe": self.stripe,
            "waited_ms": self.waited_ms,
            "bound_ms": self.bound_ms,
            "batch_len": self.batch_len,
            "entries_placed": self.entries_placed,
            "ring_capacity": self.ring_capacity,
            "drainer": self.drainer.as_str(),
            "flusher_healthy": self.flusher_healthy,
        })
    }
}

impl fmt::Display for WalBackpressureTimeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "WAL append gave up after waiting {} ms: stripe {} ring buffer full and nothing \
             drained it within the {} ms bound ({}/{} entries placed); ",
            self.waited_ms, self.stripe, self.bound_ms, self.entries_placed, self.batch_len
        )?;
        match self.drainer {
            WalDrainer::BackgroundFlusher if self.flusher_healthy => f.write_str(
                "the background flusher is slow or stalled (check \
                 ConcurrentWalSystem::is_healthy)",
            ),
            WalDrainer::BackgroundFlusher => f.write_str(
                "the background flusher may be dead or wedged: \
                 ConcurrentWalSystem::is_healthy is false",
            ),
            WalDrainer::BlockedFlusher => f.write_str(
                "the ring was already full, and the background flusher cannot drain it while \
                 this commit holds the group-commit membership lock",
            ),
            WalDrainer::CallingThread => f.write_str(
                "no consumer is draining the buffer (Synchronous mode drains on the calling \
                 thread, only after the append returns)",
            ),
        }
    }
}

/// Errors related to storage operations.
///
/// Non-exhaustive: new variants can come in a minor release.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum StorageError {
    /// Node with the given ID was not found.
    #[error("Node not found: {0}")]
    NodeNotFound(NodeId),
    /// Edge with the given ID was not found.
    #[error("Edge not found: {0}")]
    EdgeNotFound(EdgeId),
    /// Version with the given ID was not found.
    #[error("Version not found: {0}")]
    VersionNotFound(VersionId),
    /// Attempted to create a node/edge with an ID that already exists.
    #[error("Duplicate {kind} ID: {id}")]
    DuplicateId {
        /// The duplicate ID
        id: String,
        /// The kind of entity (node/edge)
        kind: String,
    },
    /// Invalid property value or type.
    #[error("Invalid property '{key}': {reason}")]
    InvalidProperty {
        /// The property key
        key: String,
        /// Why the property is invalid
        reason: String,
    },
    /// Database is in an inconsistent state.
    #[error("Inconsistent database state: {reason}")]
    InconsistentState {
        /// Why the state is inconsistent
        reason: String,
    },
    /// Write-ahead log error.
    #[error("Write-ahead log error: {reason}")]
    WalError {
        /// The error reason
        reason: String,
    },
    /// A WAL append stopped because a stripe ring buffer stayed full
    /// (Issue #3800). Distinct from [`WalError`](Self::WalError): a retry of
    /// a framed transaction is safe, and
    /// [`WalBackpressureTimeout::is_transient`] tells if a retry can succeed.
    #[error("{0}")]
    WalBackpressureTimeout(WalBackpressureTimeout),
    /// A runtime WAL keyring install was attempted while one is already present
    /// (Issue #3616 PR3). Distinct from the generic [`WalError`](Self::WalError)
    /// so the enable engine can classify this **precondition** failure as
    /// `FAILED_PRECONDITION` (a caller cannot enable an already-encrypted WAL)
    /// while genuine WAL I/O / seal-and-reopen faults keep falling through to
    /// `INTERNAL`.
    #[error("WAL keyring already installed: {reason}")]
    WalKeyringAlreadyInstalled {
        /// The rejection reason.
        reason: String,
    },
    /// A runtime WAL keyring UNINSTALL was attempted while none is present
    /// (Issue #3616 PR4). The mirror of
    /// [`WalKeyringAlreadyInstalled`](Self::WalKeyringAlreadyInstalled): distinct
    /// from the generic [`WalError`](Self::WalError) so the disable engine can
    /// classify this **precondition** failure as `FAILED_PRECONDITION` (a caller
    /// cannot disable encryption on an already-plaintext WAL) while genuine WAL
    /// I/O / seal-and-reopen faults keep falling through to `INTERNAL`.
    #[error("WAL keyring not installed: {reason}")]
    WalKeyringNotInstalled {
        /// The rejection reason.
        reason: String,
    },
    /// A runtime INDEX keyring install was attempted while one is already present
    /// (Issue #3708). The index-tier mirror of
    /// [`WalKeyringAlreadyInstalled`](Self::WalKeyringAlreadyInstalled): distinct
    /// from the generic [`InconsistentState`](Self::InconsistentState) so the
    /// enable engine can classify this **precondition** failure as
    /// `FAILED_PRECONDITION` (a caller cannot enable an already-encrypted index
    /// tier) while genuine index I/O faults keep falling through to `INTERNAL`.
    #[error("index keyring already installed: {reason}")]
    IndexKeyringAlreadyInstalled {
        /// The rejection reason.
        reason: String,
    },
    /// A runtime COLD keyring install was attempted while one is already present
    /// (Issue #3708). The cold-tier mirror of
    /// [`IndexKeyringAlreadyInstalled`](Self::IndexKeyringAlreadyInstalled) and
    /// [`WalKeyringAlreadyInstalled`](Self::WalKeyringAlreadyInstalled): distinct
    /// from the generic [`InconsistentState`](Self::InconsistentState) so the
    /// double-install **precondition** maps to `FAILED_PRECONDITION` rather than
    /// `INTERNAL`, keeping all three tiers' install-seam rejections classified
    /// alike.
    #[error("cold keyring already installed: {reason}")]
    ColdKeyringAlreadyInstalled {
        /// The rejection reason.
        reason: String,
    },
    /// Opening a data directory was refused because its unreplayed WAL tail is a
    /// **pre-v13** (0.1.x) segment, which encodes node/edge labels as raw
    /// process-local interner ids (Issue #3746).
    ///
    /// Replaying such a tail under a differently-ordered `GLOBAL_INTERNER` would
    /// silently resolve those ids to the WRONG strings — corrupting the labels of
    /// every entity recovered from the tail — and the original string was never
    /// written to disk, so it cannot be recovered at replay time. Distinct from
    /// the generic [`CorruptedData`](Self::CorruptedData) / [`WalError`](Self::WalError)
    /// so this **precondition** failure classifies as `FAILED_PRECONDITION` (the
    /// caller must drain/checkpoint the WAL on the old version before upgrading)
    /// rather than `INTERNAL`, mirroring the keyring-precondition variants above.
    /// It is non-retriable: reopening the same directory cannot succeed until the
    /// operator drains the tail.
    #[error("pre-v13 (0.1.x) WAL tail cannot be replayed safely: {reason}")]
    PreV13WalTailRequiresMigration {
        /// The refusal reason, including remediation guidance.
        reason: String,
    },
    /// Checkpoint error.
    #[error("Checkpoint error: {reason}")]
    CheckpointError {
        /// The error reason
        reason: String,
    },
    /// I/O error during persistence operations.
    #[error("I/O error: {0}")]
    IoError(String),
    /// Corrupted data detected.
    #[error("Corrupted data: {0}")]
    CorruptedData(String),
    /// Index persistence error with structured category information.
    #[error("Persistence error [{kind}]: {message}")]
    PersistenceErrorWithKind {
        /// Persistence error category.
        kind: PersistenceErrorKind,
        /// Human-readable error message.
        message: String,
    },
    /// Legacy index persistence error message.
    ///
    /// This variant stores only a formatted message and does not retain structured
    /// persistence error category information.
    #[error("Persistence error: {0}")]
    PersistenceError(String),
    /// Property with the given key was not found.
    #[error("Property not found: {0}")]
    PropertyNotFound(String),
    /// Invalid ID value (out of range or reserved).
    #[error(
        "Invalid {id_type} ID {id}: exceeds maximum allowed value {max} (reserved range for internal use)",
        max = crate::core::id::MAX_VALID_ID
    )]
    InvalidId {
        /// The invalid ID value
        id: u64,
        /// The type of ID (node/edge/version)
        id_type: &'static str,
    },
    /// Capacity limit exceeded (DoS protection).
    #[error("Capacity exceeded for {resource}: current={current}, limit={limit} (DoS protection)")]
    CapacityExceeded {
        /// The resource that exceeded capacity
        resource: String,
        /// Current count
        current: usize,
        /// Maximum allowed
        limit: usize,
    },
    /// A per-principal quota was exceeded (Issue #3678).
    ///
    /// Distinct from the global [`Self::CapacityExceeded`] so the two can be
    /// classified differently: a per-principal quota breach is a **transient
    /// fairness** limit (another of this principal's subscriptions may drop),
    /// mapping to the MCP/HTTP `RESOURCE_EXHAUSTED` code with `retriable: true`,
    /// whereas the global cap keeps its existing mapping. Raised when a principal
    /// already holds `limit` concurrently-live changefeed subscriptions.
    #[error(
        "Per-principal quota exceeded for principal '{principal}': current={current}, limit={limit}"
    )]
    PrincipalQuotaExceeded {
        /// The principal id whose quota was exceeded.
        principal: String,
        /// The principal's current live-subscription count.
        current: usize,
        /// The principal's configured maximum.
        limit: usize,
    },
    /// A Mutex lock was poisoned (a thread panicked while holding the lock).
    ///
    /// This indicates severe internal corruption. The affected resource cannot be
    /// safely accessed.
    #[error("Lock poisoned for {resource}: a thread panicked while holding the lock")]
    LockPoisoned {
        /// The resource whose lock was poisoned
        resource: String,
    },
    /// Encryption or decryption operation failed.
    #[error("Encryption error: {0}")]
    Encryption(String),
    /// Key provider could not load or access the encryption key.
    #[error("Key provider error: {0}")]
    KeyProvider(String),
}

impl StorageError {
    /// Create an I/O error with a message.
    pub fn io_error<S: Into<String>>(msg: S) -> Self {
        StorageError::IoError(msg.into())
    }

    /// Create a corruption error with a message.
    pub fn corruption<S: Into<String>>(msg: S) -> Self {
        StorageError::CorruptedData(msg.into())
    }

    /// Create a persistence error with a message.
    pub fn persistence<S: Into<String>>(msg: S) -> Self {
        StorageError::PersistenceError(msg.into())
    }

    /// Create a persistence error with explicit category information.
    pub fn persistence_with_kind<S: Into<String>>(kind: PersistenceErrorKind, msg: S) -> Self {
        StorageError::PersistenceErrorWithKind {
            kind,
            message: msg.into(),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl From<crate::storage::index_persistence::IndexPersistenceError> for StorageError {
    fn from(e: crate::storage::index_persistence::IndexPersistenceError) -> Self {
        let kind = PersistenceErrorKind::from(&e);
        StorageError::PersistenceErrorWithKind {
            kind,
            message: e.to_string(),
        }
    }
}

impl From<crate::encryption::EncryptionError> for StorageError {
    fn from(e: crate::encryption::EncryptionError) -> Self {
        StorageError::Encryption(e.to_string())
    }
}

impl From<crate::encryption::KeyProviderError> for StorageError {
    fn from(e: crate::encryption::KeyProviderError) -> Self {
        StorageError::KeyProvider(e.to_string())
    }
}

/// Errors related to temporal constraints and bi-temporal operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TemporalError {
    /// Transaction time is not monotonically increasing.
    #[error("Transaction time must be monotonic: previous={previous}, attempted={attempted}")]
    NonMonotonicTransactionTime {
        /// The previous transaction time
        previous: Timestamp,
        /// The attempted transaction time
        attempted: Timestamp,
    },
    /// Invalid time range (start > end).
    #[error("Invalid time range: start={start} > end={end}")]
    InvalidTimeRange {
        /// The start timestamp
        start: Timestamp,
        /// The end timestamp
        end: Timestamp,
    },
    /// Invalid timestamp (exceeds valid range).
    #[error("Invalid timestamp {timestamp}: {reason}")]
    InvalidTimestamp {
        /// The invalid timestamp
        timestamp: Timestamp,
        /// Why the timestamp is invalid
        reason: String,
    },
    /// Temporal paradox detected (e.g., deleting before creating).
    #[error("Temporal paradox: {reason}")]
    TemporalParadox {
        /// Description of the paradox
        reason: String,
    },
    /// Valid time precedes creation.
    #[error("Valid time ({valid_time}) precedes creation time ({creation_time})")]
    ValidTimeBeforeCreation {
        /// The valid time timestamp
        valid_time: Timestamp,
        /// The creation time timestamp
        creation_time: Timestamp,
    },
    /// Attempted to modify closed version.
    #[error("Version {version_id} is already closed")]
    VersionAlreadyClosed {
        /// The version ID
        version_id: VersionId,
    },
    /// Version chain is corrupted.
    #[error("Corrupted version chain for {entity_id}: {reason}")]
    CorruptedVersionChain {
        /// The entity ID
        entity_id: String,
        /// Why the chain is corrupted
        reason: String,
    },
    /// Anchor not found in version chain.
    #[error("Missing anchor in version chain for {entity_id}")]
    MissingAnchor {
        /// The entity ID
        entity_id: String,
    },
    /// Maximum recursion depth exceeded during version reconstruction.
    ///
    /// This error indicates either a corrupted version chain (possible cycle)
    /// or an unusually long delta chain that exceeds the safety limit.
    #[error(
        "Maximum recursion depth ({max_depth}) exceeded while reconstructing {entity_id}: possible corrupted version chain or cycle"
    )]
    MaxDepthExceeded {
        /// The maximum depth that was exceeded
        max_depth: usize,
        /// The entity ID being reconstructed
        entity_id: String,
    },
    /// Node did not exist at the specified point in bi-temporal time.
    #[error(
        "Node {node_id} did not exist at valid_time={valid_time}, transaction_time={transaction_time}"
    )]
    NodeNotFoundAtTime {
        /// The node ID that was queried
        node_id: NodeId,
        /// The valid time timestamp
        valid_time: Timestamp,
        /// The transaction time timestamp
        transaction_time: Timestamp,
    },
    /// Version was not found.
    #[error("Version {0} not found")]
    VersionNotFound(VersionId),
    /// HLC logical counter overflow.
    ///
    /// This occurs when the logical counter would exceed u32::MAX, which theoretically
    /// requires 4+ billion events at the same microsecond wallclock. In practice, this
    /// indicates severe clock drift or a pathological workload.
    #[error(
        "HLC logical counter overflow at wallclock={wallclock}: current_logical={current_logical} would exceed u32::MAX"
    )]
    LogicalCounterOverflow {
        /// The wallclock at which overflow occurred
        wallclock: i64,
        /// The current logical counter value (u32::MAX)
        current_logical: u32,
    },
    /// Valid time is too far in the future.
    ///
    /// This prevents users from forward-dating facts decades or centuries into the future,
    /// which could be either an accident or a DoS attack attempting to fill the database
    /// with far-future timestamps.
    #[error(
        "valid_from {valid_from} is too far in future (current: {current_time}, max offset: {max_future_offset_us}\u{b5}s)"
    )]
    ValidTimeTooFarInFuture {
        /// The attempted valid_from timestamp
        valid_from: Timestamp,
        /// The current system time
        current_time: Timestamp,
        /// Maximum allowed future offset in microseconds
        max_future_offset_us: i64,
    },
    /// Valid time precedes entity creation.
    ///
    /// This prevents backdating a fact's valid_time to before the entity existed.
    /// For example, you cannot update a node with valid_from=Jan 1 if the node
    /// was created on Feb 1.
    #[error(
        "valid_from {valid_from} is before entity creation time {entity_creation_time} for {entity_id}"
    )]
    ValidTimeBeforeEntityCreation {
        /// The attempted valid_from timestamp
        valid_from: Timestamp,
        /// When the entity was created
        entity_creation_time: Timestamp,
        /// The entity ID (for error context)
        entity_id: String,
    },
}

/// Errors related to query operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum QueryError {
    /// Query syntax error.
    #[error("Query syntax error: {message}")]
    SyntaxError {
        /// The error message
        message: String,
    },
    /// Query uses a feature that is not currently supported.
    #[error("Unsupported query feature: {feature}")]
    UnsupportedFeature {
        /// The unsupported feature description.
        feature: String,
    },
    /// Invalid query parameter.
    #[error("Invalid query parameter '{parameter}': {reason}")]
    InvalidParameter {
        /// The parameter name
        parameter: String,
        /// Why it's invalid
        reason: String,
    },
    /// Query timeout.
    #[error("Query timeout after {duration_ms} ms")]
    Timeout {
        /// Duration in milliseconds
        duration_ms: u64,
    },
    /// Query result limit exceeded.
    #[error("Query result limit ({limit}) exceeded")]
    LimitExceeded {
        /// The limit that was exceeded
        limit: usize,
    },
    /// Invalid traversal (e.g., edge doesn't connect specified nodes).
    #[error("Invalid graph traversal: {reason}")]
    InvalidTraversal {
        /// Why the traversal is invalid
        reason: String,
    },
    /// Type mismatch in query.
    #[error("Type mismatch: expected {expected}, got {actual}")]
    TypeMismatch {
        /// The expected type
        expected: String,
        /// The actual type
        actual: String,
    },
    /// Query execution error (runtime failure).
    #[error("Query execution error: {message}")]
    ExecutionError {
        /// The error message
        message: String,
    },
    /// Required index not found during query planning.
    #[error("{}", format_index_not_found(index_type, property_name, hint))]
    IndexNotFound {
        /// The type of index required (e.g., "vector")
        index_type: String,
        /// The property name being indexed
        property_name: String,
        /// Optional hint on how to fix the issue
        hint: Option<String>,
    },
    /// A per-query resource limit was exceeded (Issue #3368 engine lane).
    ///
    /// Raised cooperatively by [`crate::query::executor::iterators::ResourceGuardIterator`]
    /// while draining a query's result stream. `dimension` is the stable
    /// snake_case token from [`crate::query::limits::LimitDimension::as_str`]
    /// (`"wall_clock_timeout"`, `"result_rows"`, or `"memory_bytes"`), so a
    /// caller can branch on it without string-matching the display message.
    /// `retriable` is `true` only for the wall-clock timeout (a read-only
    /// re-run is safe); row/memory breaches are `false` (re-running the same
    /// query deterministically breaches again).
    #[error("query exceeded {dimension} limit of {limit} (consumed {consumed})")]
    ResourceExhausted {
        /// The stable dimension token that was breached.
        dimension: &'static str,
        /// The configured limit for that dimension.
        limit: u64,
        /// How much of the dimension's budget was actually consumed.
        consumed: u64,
        /// Whether retrying the same query is expected to succeed.
        retriable: bool,
    },
}

/// Format the `IndexNotFound` display message with optional hint.
fn format_index_not_found(index_type: &str, property_name: &str, hint: &Option<String>) -> String {
    let mut msg = format!(
        "Query requires {} index on '{}' property which is not enabled",
        index_type, property_name
    );
    if let Some(hint_msg) = hint {
        msg.push_str(&format!(". Hint: {}", hint_msg));
    }
    msg
}

/// Errors related to transaction operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TransactionError {
    /// Transaction is not in the correct state for this operation.
    #[error("Transaction in invalid state: expected {expected}, got {current}")]
    InvalidState {
        /// The current state
        current: String,
        /// The expected state
        expected: String,
    },
    /// Transaction has already been committed.
    #[error("Transaction {tx_id} has already been committed")]
    AlreadyCommitted {
        /// The transaction ID
        tx_id: u64,
    },
    /// Transaction has been aborted.
    #[error("Transaction {tx_id} has been aborted")]
    Aborted {
        /// The transaction ID
        tx_id: u64,
    },
    /// Write conflict detected.
    #[error("Write conflict on {entity_id}: {reason}")]
    WriteConflict {
        /// The entity ID involved in the conflict
        entity_id: String,
        /// Why there's a conflict
        reason: String,
    },
    /// Snapshot Isolation serialization failure (write-write conflict).
    ///
    /// This occurs when two concurrent transactions try to modify the same entity
    /// and one commits after the other's snapshot was taken.
    #[error("Serialization failure on {entity}: {reason}")]
    SerializationFailure {
        /// The entity involved in the conflict
        entity: String,
        /// Why serialization failed
        reason: String,
    },
    /// Validation failed before commit.
    #[error("Transaction validation failed: {reason}")]
    ValidationFailed {
        /// Why validation failed
        reason: String,
    },
    /// Commit failed.
    #[error("Transaction commit failed: {reason}")]
    CommitFailed {
        /// Why commit failed
        reason: String,
    },
    /// Rollback failed.
    #[error("Transaction rollback failed: {reason}")]
    RollbackFailed {
        /// Why rollback failed
        reason: String,
    },
    /// A Mutex lock was poisoned (a thread panicked while holding the lock).
    ///
    /// This indicates severe internal corruption. The affected resource cannot be
    /// safely accessed, and the transaction must be aborted.
    #[error("Lock poisoned for {resource}: a thread panicked while holding the lock")]
    LockPoisoned {
        /// The resource whose lock was poisoned
        resource: String,
    },
    /// Compare-and-set (CAS) precondition failure (Issue #3577).
    ///
    /// A conditional write (`compare_and_set_node`/`compare_and_set_edge` or the
    /// `claim_with_lease` convenience) found, at commit time under the
    /// commit-serialization guard, that the entity's committed `current_version`
    /// did not equal the caller-supplied `expected` version — and, for a lease
    /// claim, the lease was not expired either.
    ///
    /// This is a **caller-fault precondition failure**, NOT a transient
    /// serialization conflict: retrying the *same* call with the same stale
    /// `expected` version can never succeed (the claim was lost to another
    /// writer), so it is non-retriable. It maps to the MCP `FAILED_PRECONDITION`
    /// code, deliberately distinct from the retriable `SerializationFailure`.
    ///
    /// `actual` is the entity's current head version at commit time, or `None`
    /// when the entity does not exist (never created, or fully deleted).
    #[error("{}", format_cas_mismatch(*expected, actual))]
    CasMismatch {
        /// The version the caller expected the entity's head to still be.
        expected: VersionId,
        /// The entity's actual committed head version, or `None` if absent.
        actual: Option<VersionId>,
    },
    /// A fenced claim's supplied fence token was not strictly greater than the
    /// entity's committed fence at commit time (DBOS Phase 3e).
    ///
    /// The monotonic fence guards against a zombie writer / stale-fence steal:
    /// under the commit-serialization guard the committed fence is re-read, and
    /// a claim is admitted only when `new_fence > stored`. A collision (two
    /// stealers computing the same `new_fence` from a stale read) makes the
    /// second one fail here.
    ///
    /// This is a **caller-fault precondition failure**, NOT a transient
    /// conflict: the correct response is to re-read the current fence and
    /// recompute a strictly-greater one, so it is non-retriable (maps to MCP
    /// `FAILED_PRECONDITION`, like `CasMismatch`).
    ///
    /// # Crash-durable fence (Issue #3413)
    ///
    /// The fence re-check runs BEFORE the WAL append (under `current_timestamp`,
    /// which is held across apply and serializes commits end-to-end), so a claim
    /// rejected with `FenceTooLow` appends **no WAL frame** and is never
    /// re-applied by crash recovery — the stale-steal the fence prevents live
    /// stays prevented across a crash. (Previously the re-check ran after the WAL
    /// frame was durable, so a rejection could replay on recovery; Issue #3413
    /// WAL abort framing closed that, together with the sibling `CasMismatch` and
    /// #3416 write-skew checks.)
    #[error(
        "fenced claim rejected: supplied fence {new_fence} for key '{fence_key}' is not strictly \
         greater than the committed fence {stored}"
    )]
    FenceTooLow {
        /// The property key holding the monotonic fence token.
        fence_key: String,
        /// The fence value the caller tried to install.
        new_fence: i64,
        /// The entity's committed fence at commit time (`i64::MIN` when absent /
        /// non-integer, i.e. no fence was held).
        stored: i64,
    },
    /// Clock skew exceeds acceptable bounds.
    ///
    /// This occurs when the system clock jumps forward or backward by more than
    /// the configured thresholds (MAX_BACKWARD_DRIFT_US or MAX_FORWARD_JUMP_US).
    /// Such large jumps would break temporal query semantics by creating timestamps
    /// that are far in the future or violate causality.
    #[error("{}", format_clock_skew(*wallclock, *previous, *drift_us, *max_allowed))]
    ClockSkew {
        /// Current wallclock timestamp
        wallclock: i64,
        /// Previous commit timestamp
        previous: i64,
        /// Drift in microseconds (negative = backward, positive = forward)
        drift_us: i64,
        /// Maximum allowed drift for this direction
        max_allowed: i64,
    },
    /// The write was rejected because this node is a read-only replica
    /// (Issue #3355).
    ///
    /// Raised at write-transaction construction
    /// (`AletheiaDB::write_transaction`/`write_transaction_with_options`)
    /// and, as a defensive recheck against a promotion/demotion race,
    /// again at commit time
    /// (`WriteTransaction::commit_with_timestamp_inner`). A caller hitting
    /// this should redirect the write to the primary; it is never
    /// retriable against this node as-is.
    #[error("write rejected: this node is a read-only replica; writes must go to the primary")]
    ReadOnlyReplica,
}

/// Format the `CasMismatch` display message (Issue #3577).
fn format_cas_mismatch(expected: VersionId, actual: &Option<VersionId>) -> String {
    match actual {
        Some(current) => format!(
            "compare-and-set failed: expected head version {expected}, but the entity's current version is {current}"
        ),
        None => format!(
            "compare-and-set failed: expected head version {expected}, but the entity does not exist"
        ),
    }
}

/// Format the `ClockSkew` display message with computed direction.
fn format_clock_skew(wallclock: i64, previous: i64, drift_us: i64, max_allowed: i64) -> String {
    let direction = if drift_us < 0 { "backward" } else { "forward" };
    format!(
        "Clock skew too large: system clock jumped {} by {} \u{b5}s (max allowed: {} \u{b5}s). \
         Wallclock: {}, Previous: {}. This may indicate NTP adjustment or manual clock change.",
        direction,
        drift_us.abs(),
        max_allowed.abs(),
        wallclock,
        previous
    )
}

/// Errors related to uniqueness constraint operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ConstraintError {
    /// A node create or update would violate a uniqueness constraint.
    #[error(
        "Unique constraint violation on {label}.{property}: value already owned by node {existing_node_id}"
    )]
    UniqueViolation {
        /// The node label the constraint is scoped to.
        label: String,
        /// The property the constraint is on.
        property: String,
        /// The conflicting value, as a debug string.
        value: String,
        /// The NodeId that already owns this value.
        existing_node_id: crate::core::id::NodeId,
    },
    /// Enabling a constraint failed because duplicate currently-valid values exist.
    #[error(
        "Cannot enable unique constraint on {label}.{property}: duplicate value {value} exists on {node_ids:?}"
    )]
    DuplicateOnEnable {
        /// The node label the constraint was declared for.
        label: String,
        /// The property the constraint was declared for.
        property: String,
        /// One of the duplicate values.
        value: String,
        /// All node IDs that share the duplicate value (at least 2).
        node_ids: Vec<crate::core::id::NodeId>,
    },
    /// The property value type cannot be used as a unique constraint key.
    #[error(
        "Unsupported key type for unique constraint on {label}.{property}: {type_name} cannot be used as a unique key"
    )]
    UnsupportedKeyType {
        /// The node label.
        label: String,
        /// The property name.
        property: String,
        /// The type name that is not supported.
        type_name: String,
    },
    /// A create/update write violates a declared property-type schema
    /// constraint (Issue #3378): the value's type does not match the declared
    /// type for `label.property`.
    #[error(
        "Type constraint violation on {entity_kind} {label}.{property}: expected {expected_type}, got {actual_type}"
    )]
    TypeViolation {
        /// `"node"` or `"edge"`.
        entity_kind: String,
        /// The node label or edge type.
        label: String,
        /// The offending property key.
        property: String,
        /// The declared (expected) type token. Always a stable `&'static str`
        /// (from `DeclaredType::type_name`); kept static so this variant stays
        /// small and does not bloat the crate `Error` (clippy `result_large_err`).
        expected_type: &'static str,
        /// The actual value's type token (from `PropertyValue::type_name`).
        actual_type: &'static str,
    },
    /// A create/update write is missing one or more required keys declared by a
    /// schema constraint (Issue #3378). A key present with a `Null` value counts
    /// as missing when the constraint is `required` or non-`nullable`.
    #[error(
        "Missing required key(s) on {entity_kind} {label}: {}",
        missing_keys.join(", ")
    )]
    MissingRequiredKey {
        /// `"node"` or `"edge"`.
        entity_kind: String,
        /// The node label or edge type.
        label: String,
        /// The required keys that were absent or null.
        missing_keys: Vec<String>,
    },
    /// Enabling schema constraints failed because current-state entities do not
    /// conform (Issue #3378). Carries a machine-readable report: aggregated
    /// violations, the non-conforming count, and a bounded id sample. Nothing
    /// is declared when this is returned.
    #[error(
        "Cannot enable schema constraints on {entity_kind} {label}: {total_non_conforming} non-conforming entit{} (e.g. ids {sample_ids:?})",
        if *total_non_conforming == 1 { "y" } else { "ies" }
    )]
    NonConformingOnEnable {
        /// `"node"` or `"edge"`.
        entity_kind: String,
        /// The node label or edge type.
        label: String,
        /// Aggregated per-(property, reason) violations.
        violations: Vec<crate::core::constraint::ConformanceViolation>,
        /// Total number of non-conforming entities.
        total_non_conforming: usize,
        /// A bounded sample of non-conforming entity ids.
        sample_ids: Vec<u64>,
    },
}

impl ConstraintError {
    /// Structured, machine-readable `details` for the schema-constraint
    /// (Issue #3378) variants, shared by the MCP (#3234) and HTTP error
    /// surfaces so both render byte-identical metadata under `error.details`.
    ///
    /// Returns `Some(..)` only for the schema-constraint variants —
    /// [`Self::TypeViolation`], [`Self::MissingRequiredKey`], and
    /// [`Self::NonConformingOnEnable`]. The uniqueness variants
    /// ([`Self::UniqueViolation`] / [`Self::DuplicateOnEnable`] /
    /// [`Self::UnsupportedKeyType`]) return `None`: their surface-specific
    /// `details` (e.g. the MCP `UniqueViolation`'s `existing_node_id` plus
    /// legacy top-level fields) are still built at their existing call sites,
    /// so this method does not change their behavior.
    ///
    /// Every payload is **bounded**: `missing_keys` is exactly the declared
    /// required keys that were absent, `NonConformingOnEnable`'s `sample_ids`
    /// and each violation's `sample_ids` are already capped at
    /// [`crate::core::constraint::MAX_CONFORMANCE_SAMPLE_IDS`], and the
    /// aggregated `violations` list is one entry per distinct
    /// `(property, reason)` — never a per-entity dump.
    pub fn structured_details(&self) -> Option<serde_json::Value> {
        use serde_json::json;
        match self {
            ConstraintError::TypeViolation {
                entity_kind,
                label,
                property,
                expected_type,
                actual_type,
            } => Some(json!({
                "entity_kind": entity_kind,
                "label": label,
                "property": property,
                "expected_type": expected_type,
                "actual_type": actual_type,
            })),
            ConstraintError::MissingRequiredKey {
                entity_kind,
                label,
                missing_keys,
            } => Some(json!({
                "entity_kind": entity_kind,
                "label": label,
                // Always a JSON array, even for a single missing key, so a
                // caller can iterate uniformly.
                "missing_keys": missing_keys,
            })),
            ConstraintError::NonConformingOnEnable {
                entity_kind,
                label,
                violations,
                total_non_conforming,
                sample_ids,
            } => Some(json!({
                "entity_kind": entity_kind,
                "label": label,
                "total_non_conforming": total_non_conforming,
                "sample_ids": sample_ids,
                "violations": violations
                    .iter()
                    .map(|v| json!({
                        "property": v.property,
                        "reason": v.reason,
                        "sample_ids": v.sample_ids,
                    }))
                    .collect::<Vec<_>>(),
            })),
            ConstraintError::UniqueViolation { .. }
            | ConstraintError::DuplicateOnEnable { .. }
            | ConstraintError::UnsupportedKeyType { .. } => None,
        }
    }
}

/// Errors related to vector operations and validation.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum VectorError {
    /// Vector dimensions do not match.
    #[error("Vector dimension mismatch: expected {expected}, got {actual}")]
    DimensionMismatch {
        /// The expected dimension (from the first vector)
        expected: usize,
        /// The actual dimension (from the second vector)
        actual: usize,
    },
    /// Vector contains NaN (Not a Number) values.
    #[error("Vector contains {count} NaN value(s)")]
    ContainsNaN {
        /// Number of NaN values found
        count: usize,
    },
    /// Vector contains infinity values.
    #[error("Vector contains {count} infinity value(s)")]
    ContainsInfinity {
        /// Number of infinity values found
        count: usize,
    },
    /// Vector dimension exceeds maximum allowed.
    #[error("Vector dimension {dimension} exceeds maximum allowed {max_allowed}")]
    DimensionTooLarge {
        /// The actual dimension
        dimension: usize,
        /// The maximum allowed dimension
        max_allowed: usize,
    },
    /// Index is out of bounds for the vector or index structure.
    #[error("Vector index {index} out of bounds for length {len}")]
    IndexOutOfBounds {
        /// The index that was accessed
        index: usize,
        /// The valid range (0..len)
        len: usize,
    },
    /// Vector not found in storage or index.
    #[error("Vector not found: {id}")]
    NotFound {
        /// Identifier or description of the vector that was not found
        id: String,
    },
    /// Vector is invalid for the requested operation.
    #[error("Invalid vector: {reason}")]
    InvalidVector {
        /// Description of why the vector is invalid
        reason: String,
    },
    /// Sparse vector is invalid (e.g., duplicate indices, zero values).
    #[error("Invalid sparse vector: {reason}")]
    InvalidSparseVector {
        /// Description of why the sparse vector is invalid
        reason: String,
    },
    /// Error from underlying vector index implementation.
    #[error("Vector index error: {0}")]
    IndexError(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Issue #3800: WAL backpressure timeout ─────────────────────────────

    fn backpressure(drainer: WalDrainer, flusher_healthy: bool) -> WalBackpressureTimeout {
        WalBackpressureTimeout {
            stripe: 3,
            waited_ms: 120,
            bound_ms: 100,
            batch_len: 5,
            entries_placed: 4,
            ring_capacity: 8,
            drainer,
            flusher_healthy,
        }
    }

    #[test]
    fn wal_backpressure_is_transient_follows_flusher_health() {
        for drainer in [
            WalDrainer::BackgroundFlusher,
            WalDrainer::BlockedFlusher,
            WalDrainer::CallingThread,
        ] {
            assert!(backpressure(drainer, true).is_transient(), "{drainer:?}");
            assert!(!backpressure(drainer, false).is_transient(), "{drainer:?}");
        }
    }

    #[test]
    fn wal_drainer_drains_during_append_only_for_a_free_flusher() {
        assert!(WalDrainer::BackgroundFlusher.drains_during_append());
        assert!(!WalDrainer::BlockedFlusher.drains_during_append());
        assert!(!WalDrainer::CallingThread.drains_during_append());
    }

    #[test]
    fn wal_backpressure_display_names_stripe_wait_and_cause() {
        let slow = backpressure(WalDrainer::BackgroundFlusher, true).to_string();
        assert!(slow.contains("ring buffer full"), "{slow}");
        assert!(slow.contains("stripe 3"), "{slow}");
        assert!(slow.contains("120 ms"), "{slow}");
        assert!(slow.contains("100 ms bound"), "{slow}");
        assert!(slow.contains("4/5 entries placed"), "{slow}");
        assert!(slow.contains("is_healthy"), "{slow}");

        let dead = backpressure(WalDrainer::BackgroundFlusher, false).to_string();
        assert!(dead.contains("dead or wedged"), "{dead}");

        let blocked = backpressure(WalDrainer::BlockedFlusher, true).to_string();
        assert!(blocked.contains("membership lock"), "{blocked}");

        let caller = backpressure(WalDrainer::CallingThread, true).to_string();
        assert!(caller.contains("no consumer"), "{caller}");
        assert!(!caller.contains("background flusher"), "{caller}");
    }

    #[test]
    fn wal_backpressure_structured_details_shape() {
        let details = backpressure(WalDrainer::CallingThread, true).structured_details();
        assert_eq!(details["stripe"], 3);
        assert_eq!(details["waited_ms"], 120);
        assert_eq!(details["bound_ms"], 100);
        assert_eq!(details["batch_len"], 5);
        assert_eq!(details["entries_placed"], 4);
        assert_eq!(details["ring_capacity"], 8);
        assert_eq!(details["drainer"], "calling_thread");
        assert_eq!(details["flusher_healthy"], true);
        for (drainer, name) in [
            (WalDrainer::BackgroundFlusher, "background_flusher"),
            (WalDrainer::BlockedFlusher, "blocked_flusher"),
        ] {
            assert_eq!(
                backpressure(drainer, true).structured_details()["drainer"],
                name
            );
        }
    }

    #[test]
    fn test_storage_error_display() {
        let err = StorageError::NodeNotFound(NodeId::new(42).unwrap());
        assert_eq!(format!("{}", err), "Node not found: Node(42)");

        let err = StorageError::InvalidProperty {
            key: "age".to_string(),
            reason: "must be positive".to_string(),
        };
        assert!(format!("{}", err).contains("age"));
        assert!(format!("{}", err).contains("must be positive"));
    }

    #[test]
    fn test_temporal_error_display() {
        let err = TemporalError::NonMonotonicTransactionTime {
            previous: 100.into(),
            attempted: 50.into(),
        };
        assert!(format!("{}", err).contains("monotonic"));
        assert!(format!("{}", err).contains("100"));
        assert!(format!("{}", err).contains("50"));

        let err = TemporalError::TemporalParadox {
            reason: "deleted before created".to_string(),
        };
        assert!(format!("{}", err).contains("paradox"));
    }

    #[test]
    fn test_query_error_display() {
        let err = QueryError::Timeout { duration_ms: 5000 };
        assert_eq!(format!("{}", err), "Query timeout after 5000 ms");

        let err = QueryError::TypeMismatch {
            expected: "int".to_string(),
            actual: "string".to_string(),
        };
        assert!(format!("{}", err).contains("int"));
        assert!(format!("{}", err).contains("string"));
    }

    #[test]
    fn test_error_conversions() {
        let storage_err = StorageError::NodeNotFound(NodeId::new(1).unwrap());
        let err: Error = storage_err.clone().into();
        assert!(matches!(err, Error::Storage(_)));

        let temporal_err = TemporalError::TemporalParadox {
            reason: "test".to_string(),
        };
        let err: Error = temporal_err.clone().into();
        assert!(matches!(err, Error::Temporal(_)));

        let query_err = QueryError::Timeout { duration_ms: 1000 };
        let err: Error = query_err.clone().into();
        assert!(matches!(err, Error::Query(_)));
    }

    #[test]
    fn test_error_display() {
        let err = Error::Storage(StorageError::NodeNotFound(NodeId::new(42).unwrap()));
        assert!(format!("{}", err).contains("Storage error"));
        assert!(format!("{}", err).contains("Node not found"));

        let err = Error::Other("custom error".to_string());
        assert_eq!(format!("{}", err), "custom error");
    }

    #[test]
    fn test_result_type() {
        fn returns_result() -> Result<i32> {
            Ok(42)
        }

        fn returns_error() -> Result<i32> {
            Err(StorageError::NodeNotFound(NodeId::new(1).unwrap()).into())
        }

        assert_eq!(returns_result().unwrap(), 42);
        assert!(returns_error().is_err());
    }

    #[test]
    fn test_all_storage_error_variants() {
        // Test EdgeNotFound
        let err = StorageError::EdgeNotFound(EdgeId::new(1).unwrap());
        assert!(format!("{}", err).contains("Edge not found"));

        // Test VersionNotFound
        let err = StorageError::VersionNotFound(VersionId::new(1).unwrap());
        assert!(format!("{}", err).contains("Version not found"));

        // Test DuplicateId
        let err = StorageError::DuplicateId {
            id: "42".to_string(),
            kind: "node".to_string(),
        };
        assert!(format!("{}", err).contains("Duplicate"));
        assert!(format!("{}", err).contains("node"));

        // Test InconsistentState
        let err = StorageError::InconsistentState {
            reason: "test".to_string(),
        };
        assert!(format!("{}", err).contains("Inconsistent"));

        // Test WalError
        let err = StorageError::WalError {
            reason: "flush failed".to_string(),
        };
        assert!(format!("{}", err).contains("Write-ahead log"));
        assert!(format!("{}", err).contains("flush failed"));

        // Test CheckpointError
        let err = StorageError::CheckpointError {
            reason: "save failed".to_string(),
        };
        assert!(format!("{}", err).contains("Checkpoint"));
        assert!(format!("{}", err).contains("save failed"));

        // Test IoError
        let err = StorageError::IoError("file not found".to_string());
        assert!(format!("{}", err).contains("I/O error"));
        assert!(format!("{}", err).contains("file not found"));

        // Test CorruptedData
        let err = StorageError::CorruptedData("bad checksum".to_string());
        assert!(format!("{}", err).contains("Corrupted data"));
        assert!(format!("{}", err).contains("bad checksum"));

        // Test PersistenceError
        let err = StorageError::PersistenceError("failed to save index".to_string());
        assert!(format!("{}", err).contains("Persistence error"));
        assert!(format!("{}", err).contains("failed to save index"));

        // Test PersistenceErrorWithKind
        let err = StorageError::PersistenceErrorWithKind {
            kind: PersistenceErrorKind::InvalidMagic,
            message: "bad header".to_string(),
        };
        assert!(format!("{}", err).contains("invalid_magic"));
        assert!(format!("{}", err).contains("bad header"));

        // Test PropertyNotFound
        let err = StorageError::PropertyNotFound("embedding".to_string());
        assert_eq!(format!("{}", err), "Property not found: embedding");
    }

    #[test]
    fn test_all_temporal_error_variants() {
        // Test InvalidTimeRange
        let err = TemporalError::InvalidTimeRange {
            start: 100.into(),
            end: 50.into(),
        };
        assert!(format!("{}", err).contains("Invalid time range"));
        assert!(format!("{}", err).contains("100"));
        assert!(format!("{}", err).contains("50"));

        // Test ValidTimeBeforeCreation
        let err = TemporalError::ValidTimeBeforeCreation {
            valid_time: 50.into(),
            creation_time: 100.into(),
        };
        assert!(format!("{}", err).contains("precedes creation"));

        // Test VersionAlreadyClosed
        let err = TemporalError::VersionAlreadyClosed {
            version_id: VersionId::new(42).unwrap(),
        };
        assert!(format!("{}", err).contains("already closed"));
        assert!(format!("{}", err).contains("42"));

        // Test CorruptedVersionChain
        let err = TemporalError::CorruptedVersionChain {
            entity_id: "node-123".to_string(),
            reason: "missing delta".to_string(),
        };
        assert!(format!("{}", err).contains("Corrupted version chain"));
        assert!(format!("{}", err).contains("node-123"));
        assert!(format!("{}", err).contains("missing delta"));

        // Test MissingAnchor
        let err = TemporalError::MissingAnchor {
            entity_id: "edge-456".to_string(),
        };
        assert!(format!("{}", err).contains("Missing anchor"));
        assert!(format!("{}", err).contains("edge-456"));

        // Test MaxDepthExceeded
        let err = TemporalError::MaxDepthExceeded {
            max_depth: 100,
            entity_id: "node-789".to_string(),
        };
        assert!(format!("{}", err).contains("Maximum recursion depth"));
        assert!(format!("{}", err).contains("100"));
        assert!(format!("{}", err).contains("node-789"));
        assert!(format!("{}", err).contains("corrupted version chain"));
    }

    #[test]
    fn test_all_query_error_variants() {
        // Test SyntaxError
        let err = QueryError::SyntaxError {
            message: "unexpected token".to_string(),
        };
        assert!(format!("{}", err).contains("syntax error"));
        assert!(format!("{}", err).contains("unexpected token"));

        // Test InvalidParameter
        let err = QueryError::InvalidParameter {
            parameter: "limit".to_string(),
            reason: "must be positive".to_string(),
        };
        assert!(format!("{}", err).contains("Invalid query parameter"));
        assert!(format!("{}", err).contains("limit"));
        assert!(format!("{}", err).contains("must be positive"));

        // Test LimitExceeded
        let err = QueryError::LimitExceeded { limit: 1000 };
        assert!(format!("{}", err).contains("limit"));
        assert!(format!("{}", err).contains("1000"));
        assert!(format!("{}", err).contains("exceeded"));

        // Test InvalidTraversal
        let err = QueryError::InvalidTraversal {
            reason: "edge doesn't connect nodes".to_string(),
        };
        assert!(format!("{}", err).contains("Invalid graph traversal"));
        assert!(format!("{}", err).contains("edge doesn't connect nodes"));

        // Test IndexNotFound without hint
        let err = QueryError::IndexNotFound {
            index_type: "vector".to_string(),
            property_name: "embedding".to_string(),
            hint: None,
        };
        let display = format!("{}", err);
        assert!(display.contains("vector index"));
        assert!(display.contains("embedding"));
        assert!(display.contains("not enabled"));

        // Test IndexNotFound with hint
        let err = QueryError::IndexNotFound {
            index_type: "vector".to_string(),
            property_name: "embedding".to_string(),
            hint: Some("Call db.vector_index(\"embedding\").hnsw(...).enable() first".to_string()),
        };
        let display = format!("{}", err);
        assert!(display.contains("vector index"));
        assert!(display.contains("embedding"));
        assert!(display.contains("vector_index(\"embedding\").hnsw"));
    }

    #[test]
    fn test_index_persistence_error_conversion_preserves_kind() {
        let io_err = crate::storage::index_persistence::IndexPersistenceError::Serialization(
            "decode failed".to_string(),
        );
        let converted: StorageError = io_err.into();
        match converted {
            StorageError::PersistenceErrorWithKind { kind, message } => {
                assert_eq!(kind, PersistenceErrorKind::Serialization);
                assert!(message.contains("decode failed"));
            }
            other => panic!("expected PersistenceErrorWithKind, got {other:?}"),
        }
    }

    #[cfg(feature = "sql")]
    #[test]
    fn test_sql_error_conversion_preserves_semantics() {
        let converted: Error = crate::sql::SqlError::UnsupportedFeature("MATCH".to_string()).into();
        assert!(matches!(
            converted,
            Error::Query(QueryError::UnsupportedFeature { feature }) if feature == "MATCH"
        ));

        let converted: Error = crate::sql::SqlError::InvalidColumn("foo".to_string()).into();
        assert!(matches!(
            converted,
            Error::Query(QueryError::InvalidParameter { parameter, .. }) if parameter == "column"
        ));
    }

    #[cfg(feature = "observability")]
    #[test]
    #[serial_test::serial(metrics)]
    fn test_result_ext_records_storage_metric_once() {
        // Delta-based assertion (not absolute-count-after-`reset()`): the counter
        // is a process-global singleton shared across the whole test binary, so an
        // absolute assertion races any concurrent test that bumps the same counter.
        // Reading immediately before and after the single `record_error_metric()`
        // call and asserting the increment is exactly 1 preserves the "recorded
        // exactly once (not double-counted)" intent while being robust to concurrent
        // neighbors. The `metrics` serial group fences out the known same-counter
        // bumpers so the delta window is clean (de-flake, Wave-8 Lane P).
        let err: Result<()> = Err(StorageError::NodeNotFound(NodeId::new(1).unwrap()).into());
        let before = crate::observability::METRICS.snapshot().error_storage_total;
        let _ = err.record_error_metric();
        let after = crate::observability::METRICS.snapshot().error_storage_total;
        assert_eq!(
            after - before,
            1,
            "record_error_metric must record exactly one storage error"
        );
    }

    #[test]
    fn test_all_transaction_error_variants() {
        // Test InvalidState
        let err = TransactionError::InvalidState {
            current: "Committed".to_string(),
            expected: "Active".to_string(),
        };
        assert!(format!("{}", err).contains("invalid state"));
        assert!(format!("{}", err).contains("Committed"));
        assert!(format!("{}", err).contains("Active"));

        // Test AlreadyCommitted
        let err = TransactionError::AlreadyCommitted { tx_id: 123 };
        assert!(format!("{}", err).contains("already been committed"));
        assert!(format!("{}", err).contains("123"));

        // Test Aborted
        let err = TransactionError::Aborted { tx_id: 456 };
        assert!(format!("{}", err).contains("aborted"));
        assert!(format!("{}", err).contains("456"));

        // Test WriteConflict
        let err = TransactionError::WriteConflict {
            entity_id: "node-789".to_string(),
            reason: "concurrent modification".to_string(),
        };
        assert!(format!("{}", err).contains("Write conflict"));
        assert!(format!("{}", err).contains("node-789"));
        assert!(format!("{}", err).contains("concurrent modification"));

        // Test ValidationFailed
        let err = TransactionError::ValidationFailed {
            reason: "referential integrity violated".to_string(),
        };
        assert!(format!("{}", err).contains("validation failed"));
        assert!(format!("{}", err).contains("referential integrity violated"));

        // Test CommitFailed
        let err = TransactionError::CommitFailed {
            reason: "WAL write failed".to_string(),
        };
        assert!(format!("{}", err).contains("commit failed"));
        assert!(format!("{}", err).contains("WAL write failed"));

        // Test RollbackFailed
        let err = TransactionError::RollbackFailed {
            reason: "cleanup failed".to_string(),
        };
        assert!(format!("{}", err).contains("rollback failed"));
        assert!(format!("{}", err).contains("cleanup failed"));
    }

    #[test]
    fn test_transaction_error_conversions() {
        let err = TransactionError::ValidationFailed {
            reason: "test".to_string(),
        };
        let converted: Error = err.into();
        assert!(matches!(converted, Error::Transaction(_)));
    }

    #[test]
    fn test_vector_error_display() {
        let err = VectorError::DimensionMismatch {
            expected: 128,
            actual: 256,
        };
        assert!(format!("{}", err).contains("dimension mismatch"));
        assert!(format!("{}", err).contains("128"));
        assert!(format!("{}", err).contains("256"));

        let err = VectorError::ContainsNaN { count: 3 };
        assert!(format!("{}", err).contains("NaN"));
        assert!(format!("{}", err).contains("3"));

        let err = VectorError::ContainsInfinity { count: 2 };
        assert!(format!("{}", err).contains("infinity"));
        assert!(format!("{}", err).contains("2"));

        let err = VectorError::DimensionTooLarge {
            dimension: 200_000,
            max_allowed: 100_000,
        };
        assert!(format!("{}", err).contains("200000"));
        assert!(format!("{}", err).contains("100000"));

        let err = VectorError::IndexOutOfBounds { index: 10, len: 5 };
        assert_eq!(
            format!("{}", err),
            "Vector index 10 out of bounds for length 5"
        );

        let err = VectorError::NotFound {
            id: "vec_12345".to_string(),
        };
        assert_eq!(format!("{}", err), "Vector not found: vec_12345");

        let err = VectorError::InvalidVector {
            reason: "empty vector not allowed".to_string(),
        };
        assert_eq!(
            format!("{}", err),
            "Invalid vector: empty vector not allowed"
        );
    }

    #[test]
    fn test_vector_error_conversions() {
        let err = VectorError::ContainsNaN { count: 1 };
        let converted: Error = err.into();
        assert!(matches!(converted, Error::Vector(_)));

        // Test that Display works on converted error
        assert!(format!("{}", converted).contains("Vector error"));
    }

    // ==================== Error Coverage Tests ====================

    #[test]
    fn test_temporal_error_node_not_found_at_time() {
        let node_id = NodeId::new(42).unwrap();
        let err = TemporalError::NodeNotFoundAtTime {
            node_id,
            valid_time: 1000.into(),
            transaction_time: 2000.into(),
        };

        let display = format!("{}", err);
        assert!(display.contains("Node"));
        assert!(display.contains("42"));
        assert!(display.contains("1000"));
        assert!(display.contains("2000"));
        assert!(display.contains("did not exist"));
    }

    #[test]
    fn test_temporal_error_version_not_found() {
        let version_id = VersionId::new(123).unwrap();
        let err = TemporalError::VersionNotFound(version_id);

        let display = format!("{}", err);
        assert!(display.contains("Version"));
        assert!(display.contains("123"));
        assert!(display.contains("not found"));
    }

    #[test]
    fn test_temporal_error_node_not_found_at_time_conversion() {
        let node_id = NodeId::new(1).unwrap();
        let err = TemporalError::NodeNotFoundAtTime {
            node_id,
            valid_time: 1000.into(),
            transaction_time: 2000.into(),
        };

        let converted: Error = err.into();
        assert!(matches!(converted, Error::Temporal(_)));

        let display = format!("{}", converted);
        assert!(display.contains("Temporal error"));
    }

    #[test]
    fn test_temporal_error_version_not_found_conversion() {
        let version_id = VersionId::new(123).unwrap();
        let err = TemporalError::VersionNotFound(version_id);

        let converted: Error = err.into();
        assert!(matches!(converted, Error::Temporal(_)));

        let display = format!("{}", converted);
        assert!(display.contains("Temporal error"));
    }

    // =========================================================================
    // Phase 2: True Bi-Temporal Validation Error Tests
    // =========================================================================

    #[test]
    fn test_valid_time_too_far_in_future_error_display() {
        use crate::core::hlc::HybridTimestamp;

        let err = TemporalError::ValidTimeTooFarInFuture {
            valid_from: HybridTimestamp::new(2000, 0).unwrap(),
            current_time: HybridTimestamp::new(1000, 0).unwrap(),
            max_future_offset_us: 31_536_000_000_000, // 1 year
        };

        let msg = format!("{}", err);
        assert!(msg.contains("too far in future"));
        assert!(msg.contains("2000"));
        assert!(msg.contains("1000"));
        assert!(msg.contains("31536000000000"));
    }

    #[test]
    fn test_valid_time_before_entity_creation_error_display() {
        use crate::core::hlc::HybridTimestamp;

        let err = TemporalError::ValidTimeBeforeEntityCreation {
            valid_from: HybridTimestamp::new(100, 0).unwrap(),
            entity_creation_time: HybridTimestamp::new(500, 0).unwrap(),
            entity_id: "node:123".to_string(),
        };

        let msg = format!("{}", err);
        assert!(msg.contains("before entity creation"));
        assert!(msg.contains("100"));
        assert!(msg.contains("500"));
        assert!(msg.contains("node:123"));
    }

    #[test]
    fn test_clock_skew_display_negative_drift_is_backward() {
        let err = TransactionError::ClockSkew {
            wallclock: 1_000,
            previous: 1_100,
            drift_us: -100,
            max_allowed: 50,
        };

        let msg = err.to_string();
        assert!(msg.contains("Clock skew too large"));
        assert!(msg.contains("backward"));
        assert!(msg.contains("100"));
        assert!(msg.contains("max allowed: 50"));
        assert!(msg.contains("Wallclock: 1000"));
        assert!(msg.contains("Previous: 1100"));
    }

    #[test]
    fn test_clock_skew_display_zero_drift_is_forward() {
        let err = TransactionError::ClockSkew {
            wallclock: 500,
            previous: 500,
            drift_us: 0,
            max_allowed: 25,
        };

        let msg = err.to_string();
        assert!(msg.contains("Clock skew too large"));
        assert!(msg.contains("forward"));
        assert!(!msg.contains("backward"));
        assert!(msg.contains("by 0"));
    }
}
