//! Conversions into the database error types (Issue #3948): every SQL error
//! lands on the query error that `Error::classify` maps to a wire code, and
//! every index-persistence error keeps its category.

use std::path::PathBuf;

use super::*;
use crate::storage::index_persistence::IndexPersistenceError;

#[cfg(feature = "sql")]
#[test]
fn sql_errors_map_onto_query_errors() {
    use crate::sql::SqlError;

    let query = |e: SqlError| match Error::from(e) {
        Error::Query(q) => q,
        other => panic!("not a query error: {other:?}"),
    };

    assert!(matches!(
        query(SqlError::ParseError("near FROM".into())),
        QueryError::SyntaxError { message } if message == "near FROM"
    ));
    assert!(matches!(
        query(SqlError::UnsupportedFeature("JOIN".into())),
        QueryError::UnsupportedFeature { feature } if feature == "JOIN"
    ));
    for (error, parameter, reason) in [
        (
            SqlError::InvalidTable("people".into()),
            "table",
            "invalid table 'people': expected 'nodes' or 'edges'",
        ),
        (
            SqlError::InvalidColumn("x.y".into()),
            "column",
            "invalid column reference: x.y",
        ),
        (
            SqlError::InvalidTemporalClause("AS OF".into()),
            "temporal_clause",
            "invalid temporal clause: AS OF",
        ),
        (
            SqlError::InvalidTimestamp("yesterday".into()),
            "timestamp",
            "invalid timestamp: yesterday",
        ),
        (
            SqlError::MissingClause("FROM".into()),
            "clause",
            "missing required clause: FROM",
        ),
        (
            SqlError::ParameterError("$1 unbound".into()),
            "parameter",
            "$1 unbound",
        ),
    ] {
        match query(error) {
            QueryError::InvalidParameter {
                parameter: p,
                reason: r,
            } => {
                assert_eq!(p, parameter);
                assert_eq!(r, reason);
            }
            other => panic!("{parameter}: {other:?}"),
        }
    }
    assert!(matches!(
        query(SqlError::TypeError("TEXT".into())),
        QueryError::TypeMismatch { actual, .. } if actual == "TEXT"
    ));
}

#[test]
fn index_persistence_errors_keep_their_category() {
    let cases: Vec<(IndexPersistenceError, PersistenceErrorKind, &str)> = vec![
        (
            IndexPersistenceError::Corrupted {
                path: PathBuf::from("a.idx"),
                source: "bad crc".into(),
            },
            PersistenceErrorKind::Corrupted,
            "corrupted",
        ),
        (
            IndexPersistenceError::InternerMismatch {
                expected: 1,
                got: 2,
            },
            PersistenceErrorKind::InternerMismatch,
            "interner_mismatch",
        ),
        (
            IndexPersistenceError::UnsupportedVersion {
                found: 9,
                supported: 3,
            },
            PersistenceErrorKind::UnsupportedVersion,
            "unsupported_version",
        ),
        (
            IndexPersistenceError::MissingIndex {
                name: "nodes".into(),
            },
            PersistenceErrorKind::MissingIndex,
            "missing_index",
        ),
        (
            IndexPersistenceError::InvalidMagic {
                path: PathBuf::from("b.idx"),
                expected: *b"ALTH",
                got: *b"XXXX",
            },
            PersistenceErrorKind::InvalidMagic,
            "invalid_magic",
        ),
        (
            IndexPersistenceError::SizeLimitExceeded {
                message: "too big".into(),
            },
            PersistenceErrorKind::SizeLimitExceeded,
            "size_limit_exceeded",
        ),
        (
            IndexPersistenceError::InternerCapacityExceeded {
                current: 10,
                limit: 10,
            },
            PersistenceErrorKind::SizeLimitExceeded,
            "size_limit_exceeded",
        ),
        (
            IndexPersistenceError::Io(std::io::Error::other("disk")),
            PersistenceErrorKind::Io,
            "io",
        ),
        (
            IndexPersistenceError::Serialization("eof".into()),
            PersistenceErrorKind::Serialization,
            "serialization",
        ),
    ];
    for (error, kind, label) in cases {
        let message = error.to_string();
        assert_eq!(PersistenceErrorKind::from(&error), kind, "{message}");
        assert_eq!(kind.to_string(), label);
        match StorageError::from(error) {
            StorageError::PersistenceErrorWithKind {
                kind: k,
                message: m,
            } => {
                assert_eq!(k, kind);
                assert_eq!(m, message);
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(PersistenceErrorKind::Unknown.to_string(), "unknown");

    match StorageError::persistence_with_kind(PersistenceErrorKind::Io, "flush failed") {
        StorageError::PersistenceErrorWithKind { kind, message } => {
            assert_eq!(kind, PersistenceErrorKind::Io);
            assert_eq!(message, "flush failed");
        }
        other => panic!("{other:?}"),
    }
}
