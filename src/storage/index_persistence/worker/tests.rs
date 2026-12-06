/// Issue #3886: a failed shutdown persist must be reported.
#[test]
fn shutdown_persist_failure_is_reported() {
    assert!(super::report_shutdown_persist(Ok(())).is_none());
    let err = crate::core::error::Error::Storage(
        crate::core::error::StorageError::PersistenceError("disk full".to_string()),
    );
    let msg = super::report_shutdown_persist(Err(err)).expect("must report");
    assert!(
        msg.contains("shutdown") && msg.contains("disk full"),
        "got: {msg}"
    );
}

/// Issue #3799: the manifest is written only after a persist, and never
/// under the divergence fence.
#[test]
fn manifest_update_needs_a_persist_and_no_fence() {
    assert!(super::should_update_manifest(true, false));
    assert!(!super::should_update_manifest(false, false));
    assert!(!super::should_update_manifest(true, true));
    assert!(!super::should_update_manifest(false, true));
}

use super::*;
use crate::core::error::{Error, StorageError};

fn capacity_error() -> Error {
    Error::Storage(StorageError::CapacityExceeded {
        resource: "string interner".to_string(),
        current: 200,
        limit: 200,
    })
}

fn array_unsupported_error() -> Error {
    // Mirrors how the Array "not yet supported for persistence" feature-gap
    // reaches the worker: flattened into a PersistenceError string (NOT a
    // typed CapacityExceeded).
    Error::Storage(StorageError::PersistenceError(
        "Failed to persist node properties: Serialization error: Array properties are not \
             yet supported for persistence. This prevents silent data loss."
            .to_string(),
    ))
}

#[test]
fn test_deterministic_classifier_matches_typed_capacity_only() {
    // A typed CapacityExceeded (configurable interner cap) is deterministic.
    assert!(is_deterministic_persist_failure(&capacity_error()));

    // The Array "not yet supported" feature-gap is TRANSIENT: it self-heals
    // when the offending entity is edited/deleted, so it must NOT suspend.
    assert!(!is_deterministic_persist_failure(&array_unsupported_error()));

    // Pure I/O / disk failures are transient.
    assert!(!is_deterministic_persist_failure(&Error::Storage(
        StorageError::PersistenceError(
            "Failed to save graph index: No space left on device".to_string(),
        )
    )));
    assert!(!is_deterministic_persist_failure(&Error::Storage(
        StorageError::PersistenceError(
            "Failed to create graph directory: permission denied".to_string(),
        )
    )));
}

#[test]
fn test_array_unsupported_does_not_permanently_suspend() {
    // Regression (configurable interner cap review): the Array "not yet
    // supported" feature-gap must NOT permanently suspend the whole index —
    // it self-heals. It stays attemptable on the normal cadence, like any
    // transient failure.
    let suspension = PersistSuspension::default();
    for _ in 0..5 {
        assert_eq!(
            suspension.attempt("graph index", || -> crate::core::error::Result<()> {
                Err(array_unsupported_error())
            }),
            Some(false)
        );
    }
    assert!(
        !suspension.is_suspended(),
        "array-unsupported feature-gap must not permanently suspend the index"
    );
    assert_eq!(suspension.attempts(), 5);
    assert_eq!(suspension.log_emits(), 0);
}

#[test]
fn test_deterministic_failure_suspends_after_exactly_one_attempt() {
    // Regression: a deterministic CapacityExceeded must NOT be retried every
    // cycle forever. After the first attempt the index suspends and makes no
    // further attempts (observable non-spin).
    let suspension = PersistSuspension::default();

    // First call: one real attempt, deterministic failure, latches suspend.
    assert_eq!(
        suspension.attempt("graph index", || -> crate::core::error::Result<()> {
            Err(capacity_error())
        }),
        Some(false)
    );
    assert!(suspension.is_suspended());
    assert_eq!(suspension.attempts(), 1);

    // Many further cycles: all skipped, attempt count STAYS at exactly 1.
    for _ in 0..1000 {
        assert_eq!(
            suspension.attempt("graph index", || -> crate::core::error::Result<()> {
                panic!("suspended index must not run the persist closure");
            }),
            None
        );
    }
    assert_eq!(
        suspension.attempts(),
        1,
        "attempts must stop at 1 once suspended"
    );
}

#[test]
fn test_deterministic_failure_logs_exactly_once() {
    // The actionable "suspended" line is emitted exactly once (on the
    // transition into the suspended state), asserted via the emit counter.
    let suspension = PersistSuspension::default();
    for _ in 0..1000 {
        let _ = suspension.attempt("string interner", || -> crate::core::error::Result<()> {
            Err(capacity_error())
        });
    }
    assert_eq!(
        suspension.log_emits(),
        1,
        "actionable log must fire exactly once"
    );
}

#[test]
fn test_transient_failure_does_not_suspend() {
    // A transient I/O failure keeps the index attemptable on the normal
    // cadence — it must NOT latch the suspension.
    let suspension = PersistSuspension::default();
    for _ in 0..5 {
        assert_eq!(
            suspension.attempt("graph index", || -> crate::core::error::Result<()> {
                Err(Error::Storage(StorageError::PersistenceError(
                    "Failed to save graph index: No space left on device".to_string(),
                )))
            }),
            Some(false)
        );
    }
    assert!(!suspension.is_suspended());
    assert_eq!(
        suspension.attempts(),
        5,
        "transient failures keep attempting"
    );
    assert_eq!(
        suspension.log_emits(),
        0,
        "transient failures do not emit the suspend line"
    );
}

#[test]
fn test_success_keeps_index_attemptable() {
    let suspension = PersistSuspension::default();
    assert_eq!(
        suspension.attempt("graph index", || -> crate::core::error::Result<u64> {
            Ok(42)
        }),
        Some(true)
    );
    assert!(!suspension.is_suspended());
    assert_eq!(suspension.attempts(), 1);
}

/// End-to-end regression (finding 8, the actual "egregore hang" trigger):
/// drive the REAL persist pipeline (`persist_indexes` →
/// `persist_graph_index_from_snapshot`, which interns property VALUES at
/// persist time) at a tiny cap so a genuine high-cardinality value load
/// overflows the interner — then assert the real `PersistSuspension` latch
/// suspends after exactly one attempt (no spin, one log). NOT a synthetic
/// injected error: the failure originates in real value interning.
///
/// It lowers the process-global interner cap, so it runs in a SUBPROCESS.
#[test]
fn real_value_path_capacity_suspends_persistence_via_subprocess() {
    use std::process::Command;
    use std::time::{Duration, Instant};

    let exe = std::env::current_exe().expect("failed to locate current test binary");
    let mut child = Command::new(exe)
        .args([
            "--ignored",
            "--exact",
            "storage::index_persistence::worker::tests::\
                 real_value_path_capacity_suspends_persistence_helper",
        ])
        .spawn()
        .expect("failed to spawn subprocess for real-value-path suspension test");

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                assert!(status.success(), "real-value-path suspension helper failed");
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("real-value-path suspension helper did not complete");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("failed while polling subprocess: {e}"),
        }
    }
}

#[test]
#[ignore]
fn real_value_path_capacity_suspends_persistence_helper() {
    use crate::AletheiaDB;
    use crate::core::GLOBAL_INTERNER;
    use crate::core::property::PropertyMapBuilder;
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let db = AletheiaDB::open(dir.path()).expect("durable open");

    // Write nodes carrying DISTINCT string property VALUES. Values are
    // interned LAZILY at persist time (not the write path), so these writes
    // succeed regardless of the cap — exactly the "egregore hang" setup where
    // the writer sees no error and the persist thread later chokes.
    for i in 0..50 {
        db.create_node(
            "ValNode",
            PropertyMapBuilder::new()
                .insert("v", format!("distinct_value_{i}"))
                .build(),
        )
        .unwrap();
    }

    // Pin the cap just above the current interner size so persisting the
    // high-cardinality VALUES overflows partway through. This runs well within
    // the background thread's initial 1s sleep, so our manual persist is the
    // one that trips the cap (the background thread, if it later fires, only
    // suspends ITS own independent latch).
    let base = GLOBAL_INTERNER.len();
    GLOBAL_INTERNER.set_max_capacity(base + 10);

    let suspension = PersistSuspension::default();

    // First REAL persist: value interning trips a typed CapacityExceeded,
    // which the structured classifier treats as deterministic → suspend after
    // exactly one attempt.
    let r1 = suspension.attempt("graph index", || db.persist_indexes());
    assert_eq!(
        r1,
        Some(false),
        "the real persist must fail on the value-interning capacity breach"
    );
    assert!(
        suspension.is_suspended(),
        "a real value-path capacity breach must suspend background persistence"
    );
    assert_eq!(suspension.attempts(), 1);

    // Many further cycles are all SKIPPED (no spin): attempts stay at 1.
    for _ in 0..200 {
        assert_eq!(
            suspension.attempt("graph index", || db.persist_indexes()),
            None
        );
    }
    assert_eq!(
        suspension.attempts(),
        1,
        "a suspended index must make no further attempts (no CPU-pegging spin)"
    );
    assert_eq!(
        suspension.log_emits(),
        1,
        "the actionable suspend line must fire exactly once"
    );
}
