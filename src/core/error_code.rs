//! Stable error codes for all surfaces (Issue #3234, Issue #3899).
//!
//! This table maps an [`Error`] to a code and a retriable flag. The MCP
//! server, the HTTP query path, and the Python SDK use it. The HTTP
//! `from_db_error` arms add `details`, and their codes must agree with this
//! table. Do not make a new copy of the table.
//!
//! `retriable` is `true` only for temporary errors. A retry of the same call
//! can then succeed. Caller faults and internal faults are not retriable.

use std::fmt;

use crate::core::error::{
    ConstraintError, Error, QueryError, StorageError, TemporalError, TransactionError, VectorError,
};
use crate::core::lineage::LineageError;
use crate::core::namespace::NamespaceError;
use crate::core::tenant::TenantError;
#[cfg(not(target_arch = "wasm32"))]
use crate::storage::backup::BackupError;

/// A stable error code. The wire strings do not change. A later release can
/// add codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorCode {
    /// The entity does not exist.
    NotFound,
    /// The request is not valid. Fix it before you send it again.
    InvalidArgument,
    /// A declared constraint rejected the write.
    ConstraintViolation,
    /// The request is valid, but the current state does not permit it.
    FailedPrecondition,
    /// A concurrency conflict.
    Conflict,
    /// A temporary condition, for example a timeout or backpressure.
    Unavailable,
    /// A quota or a resource limit stopped the request.
    ResourceExhausted,
    /// An internal failure.
    Internal,
}

impl ErrorCode {
    /// The stable wire string, for example `"NOT_FOUND"`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "NOT_FOUND",
            Self::InvalidArgument => "INVALID_ARGUMENT",
            Self::ConstraintViolation => "CONSTRAINT_VIOLATION",
            Self::FailedPrecondition => "FAILED_PRECONDITION",
            Self::Conflict => "CONFLICT",
            Self::Unavailable => "UNAVAILABLE",
            Self::ResourceExhausted => "RESOURCE_EXHAUSTED",
            Self::Internal => "INTERNAL",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Error {
    /// The code and the retriable flag of this error.
    #[must_use]
    pub fn classify(&self) -> (ErrorCode, bool) {
        match self {
            Self::Storage(e) => storage(e),
            Self::Temporal(e) => temporal(e),
            Self::Query(e) => query(e),
            Self::Transaction(e) => transaction(e),
            Self::Vector(e) => vector(e),
            Self::Constraint(e) => constraint(e),
            Self::Provenance(_) => (ErrorCode::InvalidArgument, false),
            Self::Lineage(e) => lineage(e),
            Self::Namespace(e) => namespace(e),
            Self::Tenant(e) => tenant(e),
            // A PITR target outside the window is a caller fault. A window
            // that crosses a vocabulary change is also a caller fault.
            #[cfg(not(target_arch = "wasm32"))]
            Self::Backup(
                BackupError::TargetOutsideWindow { .. }
                | BackupError::WindowCrossesVocabularyChange { .. },
            ) => (ErrorCode::FailedPrecondition, false),
            #[cfg(not(target_arch = "wasm32"))]
            Self::Backup(_) => (ErrorCode::Internal, false),
            Self::Io(_) | Self::Other(_) => (ErrorCode::Internal, false),
            // The feature is not in this build, or it is off.
            Self::NotImplemented { .. } | Self::FailedPrecondition(_) => {
                (ErrorCode::FailedPrecondition, false)
            }
        }
    }

    /// The stable code of this error.
    #[must_use]
    pub fn code(&self) -> ErrorCode {
        self.classify().0
    }

    /// `true` if a retry of the same call can succeed.
    #[must_use]
    pub fn is_retriable(&self) -> bool {
        self.classify().1
    }
}

const fn lineage(e: &LineageError) -> (ErrorCode, bool) {
    match e {
        LineageError::SourceNotFound { .. } => (ErrorCode::NotFound, false),
        LineageError::SelfDerivation(_) | LineageError::CycleDetected { .. } => {
            (ErrorCode::InvalidArgument, false)
        }
        LineageError::AlreadyRecorded(_) => (ErrorCode::FailedPrecondition, false),
    }
}

const fn namespace(e: &NamespaceError) -> (ErrorCode, bool) {
    match e {
        NamespaceError::InvalidName { .. }
        | NamespaceError::ReservedPropertyKey { .. }
        | NamespaceError::Immutable
        | NamespaceError::ScopeConflict => (ErrorCode::InvalidArgument, false),
        NamespaceError::NotFound { .. } => (ErrorCode::NotFound, false),
        NamespaceError::AlreadyExists { .. } => (ErrorCode::Conflict, false),
    }
}

/// A tenant quota is a hard limit. A retry cannot succeed.
const fn tenant(e: &TenantError) -> (ErrorCode, bool) {
    match e {
        TenantError::InvalidId { .. } => (ErrorCode::InvalidArgument, false),
        TenantError::NotFound { .. } => (ErrorCode::NotFound, false),
        TenantError::AlreadyExists { .. } => (ErrorCode::Conflict, false),
        TenantError::QuotaExceeded { .. } => (ErrorCode::ResourceExhausted, false),
    }
}

const fn storage(e: &StorageError) -> (ErrorCode, bool) {
    match e {
        StorageError::NodeNotFound(_)
        | StorageError::EdgeNotFound(_)
        | StorageError::VersionNotFound(_)
        | StorageError::PropertyNotFound(_) => (ErrorCode::NotFound, false),
        StorageError::InvalidId { .. } | StorageError::InvalidProperty { .. } => {
            (ErrorCode::InvalidArgument, false)
        }
        // A retry with the same ID cannot succeed.
        StorageError::DuplicateId { .. } => (ErrorCode::Conflict, false),
        // The system refuses the request in its current state.
        StorageError::CapacityExceeded { .. }
        | StorageError::WalKeyringAlreadyInstalled { .. }
        | StorageError::WalKeyringNotInstalled { .. }
        | StorageError::IndexKeyringAlreadyInstalled { .. }
        | StorageError::ColdKeyringAlreadyInstalled { .. }
        | StorageError::PreV13WalTailRequiresMigration { .. } => {
            (ErrorCode::FailedPrecondition, false)
        }
        // A fairness quota (Issue #3678). A retry with backoff can succeed.
        StorageError::PrincipalQuotaExceeded { .. } => (ErrorCode::ResourceExhausted, true),
        // Backpressure (Issue #3800). A retry is safe: the entry is not in the
        // WAL. If the flusher is down, a retry cannot succeed.
        StorageError::WalBackpressureTimeout(t) if t.is_transient() => {
            (ErrorCode::Unavailable, true)
        }
        StorageError::WalBackpressureTimeout(_)
        | StorageError::InconsistentState { .. }
        | StorageError::WalError { .. }
        | StorageError::CheckpointError { .. }
        | StorageError::IoError(_)
        | StorageError::CorruptedData(_)
        | StorageError::PersistenceErrorWithKind { .. }
        | StorageError::PersistenceError(_)
        | StorageError::LockPoisoned { .. }
        | StorageError::Encryption(_)
        | StorageError::KeyProvider(_) => (ErrorCode::Internal, false),
    }
}

const fn temporal(e: &TemporalError) -> (ErrorCode, bool) {
    match e {
        TemporalError::NodeNotFoundAtTime { .. } | TemporalError::VersionNotFound(_) => {
            (ErrorCode::NotFound, false)
        }
        TemporalError::InvalidTimeRange { .. }
        | TemporalError::InvalidTimestamp { .. }
        | TemporalError::ValidTimeBeforeCreation { .. }
        | TemporalError::ValidTimeTooFarInFuture { .. }
        | TemporalError::ValidTimeBeforeEntityCreation { .. } => {
            (ErrorCode::InvalidArgument, false)
        }
        TemporalError::VersionAlreadyClosed { .. } => (ErrorCode::FailedPrecondition, false),
        // A clock error stops at a later tick. A retry can succeed.
        TemporalError::NonMonotonicTransactionTime { .. }
        | TemporalError::LogicalCounterOverflow { .. } => (ErrorCode::Unavailable, true),
        // `TemporalParadox` means the system clock is before the epoch. That
        // is a server fault, not a caller fault.
        TemporalError::TemporalParadox { .. }
        | TemporalError::CorruptedVersionChain { .. }
        | TemporalError::MissingAnchor { .. }
        | TemporalError::MaxDepthExceeded { .. } => (ErrorCode::Internal, false),
    }
}

/// Only a write that a declared constraint rejects is `CONSTRAINT_VIOLATION`.
/// A failed enable is a state problem. A bad key type in the enable request
/// is `INVALID_ARGUMENT`.
const fn constraint(e: &ConstraintError) -> (ErrorCode, bool) {
    match e {
        ConstraintError::UniqueViolation { .. }
        | ConstraintError::TypeViolation { .. }
        | ConstraintError::MissingRequiredKey { .. } => (ErrorCode::ConstraintViolation, false),
        ConstraintError::UnsupportedKeyType { .. } => (ErrorCode::InvalidArgument, false),
        ConstraintError::DuplicateOnEnable { .. }
        | ConstraintError::NonConformingOnEnable { .. } => (ErrorCode::FailedPrecondition, false),
    }
}

const fn query(e: &QueryError) -> (ErrorCode, bool) {
    match e {
        QueryError::SyntaxError { .. }
        | QueryError::UnsupportedFeature { .. }
        | QueryError::InvalidParameter { .. }
        | QueryError::LimitExceeded { .. }
        | QueryError::InvalidTraversal { .. }
        | QueryError::TypeMismatch { .. } => (ErrorCode::InvalidArgument, false),
        QueryError::Timeout { .. } => (ErrorCode::Unavailable, true),
        QueryError::IndexNotFound { .. } => (ErrorCode::FailedPrecondition, false),
        QueryError::ExecutionError { .. } => (ErrorCode::Internal, false),
        // The engine sets the flag per dimension (Issue #3368).
        QueryError::ResourceExhausted { retriable, .. } => {
            (ErrorCode::ResourceExhausted, *retriable)
        }
    }
}

const fn transaction(e: &TransactionError) -> (ErrorCode, bool) {
    match e {
        TransactionError::SerializationFailure { .. }
        | TransactionError::WriteConflict { .. }
        | TransactionError::Aborted { .. } => (ErrorCode::Conflict, true),
        // A retry of the same call cannot succeed. Examples: a lost CAS
        // (Issue #3577), a low fence, a read-only replica (Issue #3355).
        TransactionError::InvalidState { .. }
        | TransactionError::AlreadyCommitted { .. }
        | TransactionError::ValidationFailed { .. }
        | TransactionError::CasMismatch { .. }
        | TransactionError::FenceTooLow { .. }
        | TransactionError::ReadOnlyReplica => (ErrorCode::FailedPrecondition, false),
        TransactionError::ClockSkew { .. } => (ErrorCode::Unavailable, true),
        TransactionError::CommitFailed { .. }
        | TransactionError::RollbackFailed { .. }
        | TransactionError::LockPoisoned { .. } => (ErrorCode::Internal, false),
    }
}

const fn vector(e: &VectorError) -> (ErrorCode, bool) {
    match e {
        VectorError::NotFound { .. } => (ErrorCode::NotFound, false),
        VectorError::DimensionMismatch { .. }
        | VectorError::ContainsNaN { .. }
        | VectorError::ContainsInfinity { .. }
        | VectorError::DimensionTooLarge { .. }
        | VectorError::IndexOutOfBounds { .. }
        | VectorError::InvalidVector { .. }
        | VectorError::InvalidSparseVector { .. } => (ErrorCode::InvalidArgument, false),
        VectorError::IndexError(_) => (ErrorCode::Internal, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::error::{WalBackpressureTimeout, WalDrainer};

    fn backpressure(flusher_healthy: bool) -> Error {
        StorageError::WalBackpressureTimeout(WalBackpressureTimeout {
            stripe: 0,
            waited_ms: 250,
            bound_ms: 200,
            batch_len: 1,
            entries_placed: 0,
            ring_capacity: 4,
            drainer: WalDrainer::BackgroundFlusher,
            flusher_healthy,
        })
        .into()
    }

    #[test]
    fn transient_wal_backpressure_is_retriable_unavailable() {
        let e = backpressure(true);
        assert_eq!(e.code(), ErrorCode::Unavailable);
        assert!(e.is_retriable());
    }

    #[test]
    fn wal_backpressure_with_flusher_down_is_internal() {
        let e = backpressure(false);
        assert_eq!(e.code(), ErrorCode::Internal);
        assert!(!e.is_retriable());
    }

    #[test]
    fn caller_faults_are_not_retriable() {
        let not_found: Error =
            StorageError::NodeNotFound(crate::core::NodeId::new(1).unwrap()).into();
        assert_eq!(not_found.code(), ErrorCode::NotFound);
        assert!(!not_found.is_retriable());

        let syntax: Error = QueryError::SyntaxError {
            message: "bad".into(),
        }
        .into();
        assert_eq!(syntax.code(), ErrorCode::InvalidArgument);
        assert!(!syntax.is_retriable());

        let no_index: Error = QueryError::IndexNotFound {
            index_type: "vector".into(),
            property_name: "embedding".into(),
            hint: None,
        }
        .into();
        assert_eq!(no_index.code(), ErrorCode::FailedPrecondition);
    }

    #[test]
    fn write_conflict_is_retriable_conflict() {
        let e: Error = TransactionError::WriteConflict {
            entity_id: "node-1".into(),
            reason: "concurrent write".into(),
        }
        .into();
        assert_eq!(e.code(), ErrorCode::Conflict);
        assert!(e.is_retriable());
    }

    #[test]
    fn engine_resource_limit_keeps_its_retriable_flag() {
        let e: Error = QueryError::ResourceExhausted {
            dimension: "wall_clock_timeout",
            limit: 10,
            consumed: 11,
            retriable: true,
        }
        .into();
        assert_eq!(e.code(), ErrorCode::ResourceExhausted);
        assert!(e.is_retriable());
    }

    #[test]
    fn other_is_internal() {
        let e = Error::other("boom");
        assert_eq!(e.code(), ErrorCode::Internal);
        assert!(!e.is_retriable());
    }

    #[test]
    fn wire_strings_are_stable() {
        let all = [
            (ErrorCode::NotFound, "NOT_FOUND"),
            (ErrorCode::InvalidArgument, "INVALID_ARGUMENT"),
            (ErrorCode::ConstraintViolation, "CONSTRAINT_VIOLATION"),
            (ErrorCode::FailedPrecondition, "FAILED_PRECONDITION"),
            (ErrorCode::Conflict, "CONFLICT"),
            (ErrorCode::Unavailable, "UNAVAILABLE"),
            (ErrorCode::ResourceExhausted, "RESOURCE_EXHAUSTED"),
            (ErrorCode::Internal, "INTERNAL"),
        ];
        for (code, s) in all {
            assert_eq!(code.as_str(), s);
            assert_eq!(code.to_string(), s);
        }
    }
}
