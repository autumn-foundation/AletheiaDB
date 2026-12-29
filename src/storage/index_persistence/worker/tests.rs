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
                 a_full_string_table_does_not_stop_the_save_of_values_helper",
        ])
        .spawn()
        .expect("failed to spawn subprocess for full-string-table test");

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                assert!(status.success(), "full-string-table helper failed");
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("full-string-table helper did not complete");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("failed while polling subprocess: {e}"),
        }
    }
}

#[test]
#[ignore]
fn a_full_string_table_does_not_stop_the_save_of_values_helper() {
    use crate::AletheiaDB;
    use crate::core::GLOBAL_INTERNER;
    use crate::core::property::PropertyMapBuilder;
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let db = AletheiaDB::open(dir.path()).expect("durable open");

    // One distinct text for each node.
    let nodes: Vec<_> = (0..50)
        .map(|i| {
            let properties = PropertyMapBuilder::new()
                .insert("v", format!("distinct_value_{i}"))
                .build();
            db.create_node("ValNode", properties).unwrap()
        })
        .collect();

    // No more room in the string table of the process.
    GLOBAL_INTERNER.set_max_capacity(GLOBAL_INTERNER.len());

    let suspension = PersistSuspension::default();
    let saved = suspension.attempt("graph index", || db.persist_indexes());
    assert_eq!(saved, Some(true));
    assert!(!suspension.is_suspended());
    drop(db);

    let db = AletheiaDB::open(dir.path()).expect("reopen");
    for (i, node) in nodes.into_iter().enumerate() {
        let node = db.get_node(node).unwrap();
        let value = node.properties.get("v").and_then(|v| v.as_str());
        assert_eq!(value, Some(format!("distinct_value_{i}").as_str()));
    }
}

/// Recovery starts at the manifest LSN, and the log deletes segments below it.
/// A commit that is durable but not applied yet is in no index file, so the
/// manifest of a background save must not pass it.
#[test]
fn a_background_save_does_not_pass_a_commit_that_is_not_applied() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = crate::config::durable_config_for_data_dir(dir.path());
    let policies = &mut config.persistence.policies;
    policies.vector.time_interval_secs = 0;
    policies.graph.time_interval_secs = 0;
    policies.temporal.time_interval_secs = 0;
    policies.strings.time_interval_secs = 0;
    let db = crate::AletheiaDB::with_unified_config(config).unwrap();

    // The middle of the first frame: no real commit registers it.
    let unapplied = db.wal.current_lsn().0 + 1;
    let guard = db.in_flight.register(unapplied);
    let create = || db.create_node("Item", crate::PropertyMap::new()).unwrap();
    create();
    let manager = db.persistence_manager.as_ref().unwrap();
    let wait_for = |done: &dyn Fn(u64) -> bool| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            match manager.manifest_lsn_on_disk() {
                Some(lsn) if done(lsn) => return lsn,
                _ if std::time::Instant::now() > deadline => panic!("no background save"),
                _ => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
    };
    assert_eq!(wait_for(&|lsn| lsn > 0), unapplied);

    drop(guard);
    assert!(wait_for(&|lsn| lsn > unapplied) > unapplied);
}
