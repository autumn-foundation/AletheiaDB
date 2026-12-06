use super::*;

/// Shared deadline for the interner-cap tests that re-spawn the whole test
/// binary as a child process to run one `#[ignore]` helper in isolation.
///
/// These tests were originally hard-coded to a 30s deadline. That is fine on
/// Linux/macOS, but on the `windows-latest` CI cell the entire test binary
/// takes ~560s to run and process spawn + large debug-binary load under
/// heavy parallel load routinely blows past 30s, so the parent's poll loop
/// panics with "helper did not complete" — a false timeout, not a real hang
/// (ubuntu/macOS pass the same tests in the same run).
///
/// So: keep the POSIX default at 30s (unchanged behavior), but give Windows
/// a generous 180s. 180s is still comfortably inside the observed ~560s
/// whole-binary runtime, so a genuine hang in a single helper is still
/// detected well before the suite would otherwise finish. An env override
/// (`ALETHEIADB_SUBPROCESS_TEST_TIMEOUT_SECS`) wins on any platform, for CI
/// tuning or local debugging.
fn subprocess_test_timeout() -> std::time::Duration {
    subprocess_test_timeout_from(std::env::var("ALETHEIADB_SUBPROCESS_TEST_TIMEOUT_SECS").ok())
}

/// Resolve the subprocess-test deadline from an explicit override value.
/// Pure (no env access) so it is unit-testable without mutating process-global state.
/// A missing, malformed, or zero override falls back to the platform default
/// (Windows CI spawns a large debug binary under heavy parallel load, so ~30s is too tight there;
/// the whole test binary has been observed to take ~560s on Windows).
fn subprocess_test_timeout_from(override_secs: Option<String>) -> std::time::Duration {
    if let Some(v) = override_secs
        && let Ok(secs) = v.parse::<u64>()
        && secs > 0
    {
        return std::time::Duration::from_secs(secs);
    }
    #[cfg(windows)]
    {
        std::time::Duration::from_secs(180)
    }
    #[cfg(not(windows))]
    {
        std::time::Duration::from_secs(30)
    }
}

/// The subprocess-test deadline resolution is a pure function of the override
/// value, so it is exercised without touching any process-global env var: an
/// explicit override is honored exactly, a malformed or zero override falls
/// back to the platform default, and the default has a sane per-platform floor.
#[test]
fn subprocess_test_timeout_resolves_override_and_defaults() {
    use std::time::Duration;

    // Explicit override is honored exactly, on any platform.
    assert_eq!(
        subprocess_test_timeout_from(Some("7".to_string())),
        Duration::from_secs(7)
    );
    // Malformed and zero overrides fall back to the platform default.
    assert!(
        subprocess_test_timeout_from(Some("not-a-number".to_string())) >= Duration::from_secs(30)
    );
    assert!(subprocess_test_timeout_from(Some("0".to_string())) >= Duration::from_secs(30));
    // Default (no override) has a sane platform floor.
    let default = subprocess_test_timeout_from(None);
    assert!(default >= Duration::from_secs(30));
    #[cfg(windows)]
    assert_eq!(default, Duration::from_secs(180)); // pin the Windows margin
}

/// Configurable interner cap bounds (finding 2): `0` is rejected (it would
/// brick all writes/open), and any value at/above `u32::MAX` is clamped to
/// `u32::MAX` (ids are `AtomicU32`, so a higher cap is unreachable). Pure,
/// deterministic — does NOT touch the process-global interner, so it cannot
/// race concurrent tests.
#[test]
fn validate_interner_cap_rejects_zero_and_clamps_above_u32_max() {
    // Zero is refused with a clear, actionable error.
    let err = validate_interner_cap(0).expect_err("cap of 0 must be rejected");
    let msg = err.to_string();
    assert!(
        msg.contains("max_interned_strings"),
        "error must name the config field, got: {msg}"
    );

    // Ordinary values pass through unchanged.
    assert_eq!(validate_interner_cap(1).unwrap(), 1);
    assert_eq!(validate_interner_cap(10_000_000).unwrap(), 10_000_000);
    assert_eq!(
        validate_interner_cap(u32::MAX as usize).unwrap(),
        u32::MAX as usize
    );

    // Anything above u32::MAX is clamped down (unreachable otherwise).
    assert_eq!(
        validate_interner_cap(u32::MAX as usize + 1).unwrap(),
        u32::MAX as usize
    );
    assert_eq!(
        validate_interner_cap(usize::MAX).unwrap(),
        u32::MAX as usize
    );
}

/// Issue #3746: unit table for the `refuse_pre_v13_wal_tail` predicate that
/// the open() path runs over the computed replay window. An empty window
/// (drained dir) opens; a pre-v13 entry (`segment_version < 13`) is refused
/// with the typed `PreV13WalTailRequiresMigration` variant; a v13 entry (the
/// first string-label version) and an in-memory-constructed entry
/// (`segment_version: None`, never decoded from disk) both pass. Constructs
/// minimal `WalEntry` values with `segment_version` set explicitly — the same
/// field the segment reader stamps on decode.
#[test]
fn refuse_pre_v13_wal_tail_table() {
    use crate::storage::wal::{LSN, WalEntry, WalOperation};

    fn entry_with_version(seg: Option<u8>) -> WalEntry {
        let mut e = WalEntry::new(
            LSN(1),
            WalOperation::Checkpoint {
                lsn: LSN(1),
                timestamp: time::now(),
            },
        );
        e.segment_version = seg;
        e
    }

    // Empty replay window (drained / cleanly-checkpointed dir) -> Ok.
    assert!(refuse_pre_v13_wal_tail(&[]).is_ok());

    // A pre-v13 (0.1.x) entry in the window -> refused with the TYPED variant.
    let err = refuse_pre_v13_wal_tail(&[entry_with_version(Some(1))])
        .expect_err("a pre-v13 (segment_version=1) tail must be refused");
    assert!(
        matches!(
            err,
            crate::core::error::Error::Storage(StorageError::PreV13WalTailRequiresMigration { .. })
        ),
        "refusal must be the typed PreV13WalTailRequiresMigration variant; got: {err:?}"
    );

    // v13 (WAL_VERSION_STRING_LABELS, first string-label version) -> Ok.
    assert!(refuse_pre_v13_wal_tail(&[entry_with_version(Some(13))]).is_ok());

    // In-memory-constructed entry (no on-disk decode version) -> Ok.
    assert!(refuse_pre_v13_wal_tail(&[entry_with_version(None)]).is_ok());
}

/// `with_unified_config` rejects a zero interner cap up front (before it
/// touches the process-global interner) rather than bricking the DB. This is
/// race-free: the error is returned before any `set_max_capacity`.
#[test]
fn with_unified_config_rejects_zero_interner_cap() {
    use crate::config::AletheiaDBConfig;
    use crate::storage::index_persistence::PersistenceConfig;

    let config = AletheiaDBConfig::builder()
        .persistence(PersistenceConfig {
            max_interned_strings: 0,
            ..Default::default()
        })
        .build();
    let err = match AletheiaDB::with_unified_config(config) {
        Ok(_) => panic!("a zero interner cap must fail open(), not brick the DB"),
        Err(e) => e,
    };
    assert!(
        err.to_string().contains("max_interned_strings"),
        "error must name the config field, got: {err}"
    );
}

/// Precedence (finding 10): on the `open()`/`with_unified_config` path the
/// config field authoritatively sets the interner cap — it OVERRIDES the
/// `ALETHEIADB_MAX_INTERNED_STRINGS` env seed (which only ever seeds the
/// `GLOBAL_INTERNER` LazyLock for embedded users who never open a DB).
///
/// Runs in a SUBPROCESS with the env var injected by the parent, so the seed
/// is present from process start and the process-global mutation is isolated.
#[test]
fn config_interner_cap_overrides_env_on_open_via_subprocess() {
    use std::process::Command;
    use std::time::{Duration, Instant};

    let exe = std::env::current_exe().expect("failed to locate current test binary");
    let mut child = Command::new(exe)
        .env("ALETHEIADB_MAX_INTERNED_STRINGS", "12345")
        .args([
            "--ignored",
            "--exact",
            "db::config::ephemeral_tests::config_interner_cap_overrides_env_helper",
        ])
        .spawn()
        .expect("failed to spawn subprocess for config-vs-env precedence test");

    let timeout = subprocess_test_timeout();
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                assert!(status.success(), "config-vs-env precedence helper failed");
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("config-vs-env precedence helper did not complete within {timeout:?}");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("failed while polling subprocess: {e}"),
        }
    }
}

#[test]
#[ignore]
fn config_interner_cap_overrides_env_helper() {
    use crate::config::{AletheiaDBConfig, WalConfigBuilder};
    use crate::storage::index_persistence::PersistenceConfig;
    use tempfile::tempdir;

    // First access initializes the LazyLock interner from the injected env
    // seed (12345). This is the embedded/`new()`-only precedence.
    assert_eq!(
        crate::core::GLOBAL_INTERNER.max_capacity(),
        12345,
        "the env var must seed the interner before any DB is opened"
    );

    // Open a DB with an explicit, DIFFERENT config cap: the config field wins.
    // Use an isolated tempdir WAL so the fully-default WAL dir (a shared,
    // cwd-relative path) can't collide with stale data from another run.
    let scratch = tempdir().unwrap();
    let config = AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(scratch.path().join("wal"))
                .build(),
        )
        .persistence(PersistenceConfig {
            max_interned_strings: 777_000,
            ..Default::default()
        })
        .build();
    let _db = AletheiaDB::with_unified_config(config).expect("open must succeed");
    assert_eq!(
        crate::core::GLOBAL_INTERNER.max_capacity(),
        777_000,
        "the config field must override the env seed on the open() path"
    );
}

#[test]
fn new_uses_a_unique_tempdir_per_call() {
    let db1 = AletheiaDB::new().expect("new should succeed");
    let db2 = AletheiaDB::new().expect("new should succeed");
    let dir1 = db1
        ._tempdir
        .as_ref()
        .expect("new should attach a tempdir")
        .path()
        .to_path_buf();
    let dir2 = db2
        ._tempdir
        .as_ref()
        .expect("new should attach a tempdir")
        .path()
        .to_path_buf();
    assert_ne!(dir1, dir2, "each new() must own a distinct tempdir");
    assert!(
        dir1.exists(),
        "tempdir must exist while the database is alive"
    );
    assert!(dir2.exists());
}

#[test]
fn new_does_not_write_into_cwd() {
    let cwd = std::env::current_dir().expect("cwd");
    let db = AletheiaDB::new().expect("new should succeed");
    let wal_dir = db._tempdir.as_ref().expect("tempdir attached").path();
    assert!(
        !wal_dir.starts_with(&cwd) || wal_dir.starts_with(std::env::temp_dir()),
        "tempdir should live under the system temp root, not the cwd"
    );
}

#[test]
fn tempdir_is_removed_when_db_drops() {
    let path = {
        let db = AletheiaDB::new().expect("new should succeed");
        db._tempdir.as_ref().unwrap().path().to_path_buf()
    };
    assert!(!path.exists(), "tempdir should be cleaned up on drop");
}

#[test]
#[serial_test::serial]
fn open_from_env_with_unset_var_is_ephemeral() {
    // SAFETY: env access is single-threaded inside this serial test.
    // remove_var is unsafe under Rust edition 2024.
    unsafe {
        std::env::remove_var(crate::config::DATA_DIR_ENV);
        std::env::remove_var(crate::config::CONFIG_ENV);
    }
    let db = AletheiaDB::open_from_env().expect("open_from_env should fall back to new()");
    assert!(
        db._tempdir.is_some(),
        "unset env must yield a tempdir-backed db"
    );
}

#[cfg(feature = "config-toml")]
#[test]
#[serial_test::serial]
fn open_from_env_prefers_config_over_data_dir() {
    let scratch = tempfile::tempdir().expect("scratch tempdir");
    let config_path = scratch.path().join("config.toml");
    let toml_data_dir = scratch.path().join("toml-data");
    let env_data_dir = scratch.path().join("env-data");

    // Minimal valid TOML pointing the WAL inside `toml-data/wal`.
    // Use a TOML literal string (single quotes) so Windows backslashes
    // in the path don't trigger basic-string escape processing.
    std::fs::write(
        &config_path,
        format!(
            "[wal]\nwal_dir = '{}'\n",
            toml_data_dir.join("wal").display()
        ),
    )
    .unwrap();

    // SAFETY: serial test, single-threaded env access; required by edition 2024.
    unsafe {
        std::env::set_var(crate::config::CONFIG_ENV, &config_path);
        std::env::set_var(crate::config::DATA_DIR_ENV, &env_data_dir);
    }

    let db = AletheiaDB::open_from_env().expect("config TOML should load");
    assert!(
        db._tempdir.is_none(),
        "TOML-backed db is durable, not tempdir"
    );
    assert!(
        toml_data_dir.join("wal").exists(),
        "TOML's wal_dir must win over DATA_DIR"
    );
    assert!(
        !env_data_dir.exists(),
        "DATA_DIR should be ignored when CONFIG is set"
    );

    // SAFETY: see above.
    unsafe {
        std::env::remove_var(crate::config::CONFIG_ENV);
        std::env::remove_var(crate::config::DATA_DIR_ENV);
    }
}

/// Covers config.rs line 435: the WAL+persistence incremental-replay path that
/// runs `db.edge_id_gen.ensure_at_least(max_eid + 1)` when the incremental WAL
/// (between the last snapshot LSN and the current WAL head) contains an edge.
///
/// Achieving this requires a snapshot taken *before* the edge is written, while
/// ensuring the normal background thread does not re-snapshot on shutdown (which
/// would swallow the edge into the snapshot and leave the incremental WAL empty).
/// We do this by manually calling `persist_all_indexes`, then stopping the
/// background thread before creating the edge.
#[test]
fn wal_persistence_incremental_wal_edge_covers_edge_id_gen() {
    use crate::config::{AletheiaDBConfig, WalConfigBuilder};
    use crate::storage::index_persistence::PersistenceConfig;
    use crate::storage::index_persistence::operations::persist_all_indexes;
    use crate::storage::wal::DurabilityMode;
    use crate::{PropertyMapBuilder, WriteOps};
    use tempfile::tempdir;

    let scratch = tempdir().unwrap();
    let db_path = scratch.path().to_path_buf();

    let make_config = || {
        AletheiaDBConfig::builder()
            .wal(
                WalConfigBuilder::new()
                    .wal_dir(db_path.join("wal"))
                    .durability_mode(DurabilityMode::Synchronous)
                    .build(),
            )
            .persistence(PersistenceConfig {
                enabled: true,
                data_dir: db_path.join("indexes"),
                load_on_startup: true,
                ..Default::default()
            })
            .build()
    };

    let (n1, n2) = {
        let mut db = AletheiaDB::with_unified_config(make_config()).unwrap();
        db.unique_constraint("P", "k").enable().unwrap();
        let n1 = db
            .create_node("P", PropertyMapBuilder::new().insert("k", "a").build())
            .unwrap();
        let n2 = db
            .create_node("P", PropertyMapBuilder::new().insert("k", "b").build())
            .unwrap();

        // Snapshot now so startup sees safe_lsn = current WAL head.
        // Use .expect() rather than if-let so LLVM does not generate uncovered
        // else-branches that inflate the Codecov patch-missing count.
        let tracker = db
            .persistence_tracker
            .as_ref()
            .expect("persistence configured");
        let manager = db
            .persistence_manager
            .as_ref()
            .expect("persistence configured");
        let _ = persist_all_indexes(
            &db.current,
            &db.historical,
            &db.temporal_indexes,
            &db.wal,
            manager,
            tracker,
        );

        // Stop the background thread before it can re-snapshot on its own.
        tracker.signal_shutdown();
        let handle = db
            .persistence_thread_handle
            .take()
            .expect("background thread running");
        let _ = handle.join();

        // persist_all_indexes records safe_lsn = wal.current_lsn(), the
        // NEXT-to-allocate LSN (call it L).  The edge below receives LSN=L
        // — the exact Issue #3419 boundary.  Startup replays from the
        // manifest LSN INCLUSIVE, so the very first post-persist write is
        // recovered without burning a throwaway LSN (the old workaround
        // that this test now guards against regressing).
        db.write(|tx| tx.create_edge(n1, n2, "R", PropertyMapBuilder::new().build()))
            .unwrap();
        (n1, n2)
    };
    let _ = (n1, n2);

    // Session 2: startup loads snapshot (n1+n2 only, no edge) then replays
    // incremental WAL from LSN L INCLUSIVE (the edge, Issue #3419) →
    // max_edge_id = Some(_) → the edge_id_gen bump fires.
    {
        let db = AletheiaDB::with_unified_config(make_config()).unwrap();
        assert_eq!(
            db.edge_count(),
            1,
            "edge must be recovered from incremental WAL"
        );
        db.create_node("P", PropertyMapBuilder::new().insert("k", "a").build())
            .expect_err("constraint must survive WAL+persistence restart");
    }
}

/// Prod-upgrade regression (configurable interner cap): a durable database
/// opened under a LOW `max_interned_strings`, populated, and then REOPENED
/// under a HIGHER cap must (a) load its existing data cleanly FROM DISK, (b)
/// intern past the old cap, and (c) hit no migration/format error.
///
/// The string interner is a process-global singleton and this test lowers
/// its cap, so it runs in a SUBPROCESS to isolate the mutation from other
/// tests running concurrently (mirrors the interning.rs mutant-kill pattern).
///
/// Cold-load fidelity (finding 7): sessions 1 and 2 share one process, so the
/// helper CLEARS + re-warms the process-global interner between them —
/// reproducing a fresh-process cold start where the interner holds only the
/// warmed common strings and every other string MUST be repopulated from the
/// on-disk interner file. Without the clear, session 1's residual in-memory
/// strings would mask a broken disk→interner load. The helper asserts the
/// interner is genuinely empty of session-1 data BEFORE reopen and repopulated
/// FROM DISK after, and crosses ~1000 strings so the load path is real.
#[test]
fn interner_cap_reopen_with_higher_cap_via_subprocess() {
    use std::process::Command;
    use std::time::{Duration, Instant};

    let exe = std::env::current_exe().expect("failed to locate current test binary");
    let mut child = Command::new(exe)
        .args([
            "--ignored",
            "--exact",
            "db::config::ephemeral_tests::interner_cap_reopen_with_higher_cap_helper",
        ])
        .spawn()
        .expect("failed to spawn subprocess for interner-cap reopen test");

    let timeout = subprocess_test_timeout();
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                assert!(status.success(), "interner-cap reopen helper failed");
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("interner-cap reopen helper did not complete within {timeout:?}");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("failed while polling subprocess: {e}"),
        }
    }
}

#[test]
#[ignore]
fn interner_cap_reopen_with_higher_cap_helper() {
    use crate::PropertyMapBuilder;
    use crate::config::{AletheiaDBConfig, WalConfigBuilder};
    use crate::storage::index_persistence::PersistenceConfig;
    use crate::storage::wal::DurabilityMode;
    use tempfile::tempdir;

    let scratch = tempdir().unwrap();
    let db_path = scratch.path().to_path_buf();

    let make_config = |cap: usize| {
        AletheiaDBConfig::builder()
            .wal(
                WalConfigBuilder::new()
                    .wal_dir(db_path.join("wal"))
                    .durability_mode(DurabilityMode::Synchronous)
                    .build(),
            )
            .persistence(PersistenceConfig {
                enabled: true,
                data_dir: db_path.join("indexes"),
                load_on_startup: true,
                max_interned_strings: cap,
                ..Default::default()
            })
            .build()
    };

    // Session 1: LOW cap (3000). Intern ~1000 distinct labels + ~1000 distinct
    // property VALUES (interned at persist time) — a real load-path workload,
    // still comfortably under the cap — then persist and close.
    const N: usize = 1000;
    let probe_label = "LowCapLabel_500";
    let created = {
        let db = AletheiaDB::with_unified_config(make_config(3000)).unwrap();
        assert_eq!(crate::core::GLOBAL_INTERNER.max_capacity(), 3000);

        let mut ids = Vec::new();
        for i in 0..N {
            let label = format!("LowCapLabel_{i}");
            let id = db
                .create_node(
                    &label,
                    PropertyMapBuilder::new()
                        .insert("k", format!("v{i}"))
                        .build(),
                )
                .unwrap();
            ids.push(id);
        }
        db.persist_indexes().unwrap();
        ids.len()
    };
    assert_eq!(created, N);

    // Between sessions: reproduce a FRESH-PROCESS cold start. Dropping the
    // session-1 db does not clear the process-global interner, so clear it and
    // re-warm only the common strings — exactly the state a brand-new process's
    // LazyLock interner would hold. Now session-1's labels/values live ONLY on
    // disk; if the disk→interner load is broken, session 2 cannot resolve them.
    crate::core::GLOBAL_INTERNER.clear();
    crate::core::GLOBAL_INTERNER.warm_common_strings();
    assert!(
        crate::core::GLOBAL_INTERNER.get_id(probe_label).is_none(),
        "precondition: after clear+warm the interner must NOT hold session-1 data \
             (proving the reopen genuinely cold-loads from disk)"
    );

    // Session 2: HIGHER cap (10_000). Existing data must load clean FROM DISK
    // and interning must proceed past the old cap without any format error.
    {
        let db = AletheiaDB::with_unified_config(make_config(10_000)).unwrap();
        assert_eq!(crate::core::GLOBAL_INTERNER.max_capacity(), 10_000);
        assert_eq!(
            db.node_count(),
            created,
            "existing nodes must reload cleanly from disk after cap raise"
        );
        // The disk interner file repopulated the (previously cleared) interner:
        // a session-1 label we did NOT recreate now resolves again.
        assert!(
            crate::core::GLOBAL_INTERNER.get_id(probe_label).is_some(),
            "the on-disk interner file must repopulate the cold interner on reopen"
        );

        // Intern well past the old cap: 500 more distinct labels succeed.
        for i in 0..500 {
            let label = format!("HighCapLabel_{i}");
            db.create_node(
                &label,
                PropertyMapBuilder::new()
                    .insert("k", format!("w{i}"))
                    .build(),
            )
            .expect("interning must proceed past the old cap under the raised limit");
        }
        assert_eq!(db.node_count(), created + 500);
    }
}

/// Pure-decision coverage for the process-global interner-cap policy
/// (Issue #3724). Exhaustively pins every arm of `decide_interner_cap` without
/// touching the process-global interner, so these run in-process safely.
#[test]
fn decide_interner_cap_covers_all_arms() {
    // First open in the process establishes the baseline, even LOWER than the
    // (default 10M) seed — preserves the single-DB "low DoS bound" case.
    assert_eq!(
        decide_interner_cap(false, 10_000_000, 3_000),
        InternerCapDecision::Established(3_000),
    );
    assert_eq!(
        decide_interner_cap(false, 10_000_000, 50_000_000),
        InternerCapDecision::Established(50_000_000),
    );

    // A later open requesting MORE headroom raises the shared cap.
    assert_eq!(
        decide_interner_cap(true, 5_000, 8_000),
        InternerCapDecision::Raised(8_000),
    );

    // A later open requesting a LOWER cap keeps the higher effective cap (the
    // footgun fix) — this is the arm that emits the loud warning.
    assert_eq!(
        decide_interner_cap(true, 5_000, 2_000),
        InternerCapDecision::KeptHigher {
            requested: 2_000,
            effective: 5_000,
        },
    );

    // A later open requesting exactly the effective cap changes nothing.
    assert_eq!(
        decide_interner_cap(true, 5_000, 5_000),
        InternerCapDecision::Unchanged(5_000),
    );
}

/// Multi-DB-in-one-process regression (Issue #3724): opening a SECOND database
/// with a LOWER `max_interned_strings` must NOT lower the process-global
/// interner cap and break writes on the already-open first database. Under the
/// pre-fix last-open-wins behavior the second open would drop the shared cap to
/// its lower value; the max-of-all-opens high-water mark keeps the higher cap.
///
/// The string interner is a process-global singleton and this test drives its
/// cap through multiple opens, so it runs in a SUBPROCESS to isolate the
/// mutation from other tests running concurrently (mirrors the interning.rs
/// mutant-kill / reopen-cap subprocess pattern).
#[test]
fn interner_cap_multidb_high_water_mark_via_subprocess() {
    use std::process::Command;
    use std::time::{Duration, Instant};

    let exe = std::env::current_exe().expect("failed to locate current test binary");
    let mut child = Command::new(exe)
        .args([
            "--ignored",
            "--exact",
            "db::config::ephemeral_tests::interner_cap_multidb_high_water_mark_helper",
        ])
        .spawn()
        .expect("failed to spawn subprocess for multi-DB interner-cap test");

    let timeout = subprocess_test_timeout();
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                assert!(status.success(), "multi-DB interner-cap helper failed");
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("multi-DB interner-cap helper did not complete within {timeout:?}");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("failed while polling subprocess: {e}"),
        }
    }
}

#[test]
#[ignore]
fn interner_cap_multidb_high_water_mark_helper() {
    use crate::config::{AletheiaDBConfig, WalConfigBuilder};
    use crate::storage::index_persistence::PersistenceConfig;
    use tempfile::tempdir;

    // Each database gets its own isolated tempdir WAL so the fully-default WAL
    // dir can't collide across the four opens in this one process.
    let make_config = |cap: usize| {
        let scratch = tempdir().expect("scratch tempdir");
        let dir = scratch.path().to_path_buf();
        let config = AletheiaDBConfig::builder()
            .wal(WalConfigBuilder::new().wal_dir(dir.join("wal")).build())
            .persistence(PersistenceConfig {
                max_interned_strings: cap,
                ..Default::default()
            })
            .build();
        // Return the tempdir guard too so it outlives the open.
        (config, scratch)
    };

    let interner = &*crate::core::GLOBAL_INTERNER;

    // DB-A: the FIRST open establishes the baseline at exactly its cap (5000),
    // regardless of the 10M LazyLock seed.
    let (cfg_a, _g_a) = make_config(5_000);
    let _db_a = AletheiaDB::with_unified_config(cfg_a).expect("open A");
    assert_eq!(
        interner.max_capacity(),
        5_000,
        "the first open must establish the baseline cap exactly"
    );

    // DB-B: a SECOND open with a LOWER cap (2000) must NOT lower the shared cap.
    // Pre-fix (last-open-wins) this assertion fails — the cap would drop to 2000
    // and DB-A could start refusing writes.
    let (cfg_b, _g_b) = make_config(2_000);
    let _db_b = AletheiaDB::with_unified_config(cfg_b).expect("open B");
    assert_eq!(
        interner.max_capacity(),
        5_000,
        "a later, LOWER cap must NOT shrink the process-global interner cap \
             (Issue #3724): DB-A's write headroom must be preserved"
    );

    // DB-C: a later open with a HIGHER cap (8000) legitimately raises the cap.
    let (cfg_c, _g_c) = make_config(8_000);
    let _db_c = AletheiaDB::with_unified_config(cfg_c).expect("open C");
    assert_eq!(
        interner.max_capacity(),
        8_000,
        "a later, HIGHER cap must raise the shared cap (add headroom)"
    );

    // DB-D: a later open with the SAME cap as the current effective one is a
    // no-op and must not perturb the cap.
    let (cfg_d, _g_d) = make_config(8_000);
    let _db_d = AletheiaDB::with_unified_config(cfg_d).expect("open D");
    assert_eq!(
        interner.max_capacity(),
        8_000,
        "an equal later cap must leave the shared cap unchanged"
    );
}

/// Concurrent-opens regression (Issue #3724): many databases opened
/// simultaneously, each with a different `max_interned_strings`, must
/// deterministically converge the process-global cap to the MAX of all
/// requested caps. This exercises `INTERNER_CAP_LOCK` serializing the
/// establish/raise read-modify-write across the two atomics; without the lock
/// a lost update could leave the effective cap below the true maximum.
///
/// Process-global mutation → run in a SUBPROCESS for isolation.
#[test]
fn interner_cap_concurrent_opens_converge_to_max_via_subprocess() {
    use std::process::Command;
    use std::time::{Duration, Instant};

    let exe = std::env::current_exe().expect("failed to locate current test binary");
    let mut child = Command::new(exe)
        .args([
            "--ignored",
            "--exact",
            "db::config::ephemeral_tests::interner_cap_concurrent_opens_converge_to_max_helper",
        ])
        .spawn()
        .expect("failed to spawn subprocess for concurrent-opens interner-cap test");

    let timeout = subprocess_test_timeout();
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                assert!(
                    status.success(),
                    "concurrent-opens interner-cap helper failed"
                );
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!(
                        "concurrent-opens interner-cap helper did not complete within {timeout:?}"
                    );
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("failed while polling subprocess: {e}"),
        }
    }
}

#[test]
#[ignore]
fn interner_cap_concurrent_opens_converge_to_max_helper() {
    use crate::config::{AletheiaDBConfig, WalConfigBuilder};
    use crate::storage::index_persistence::PersistenceConfig;
    use std::sync::{Arc, Barrier, Mutex};
    use tempfile::tempdir;

    // Mixed caps; the max (9_000) appears twice so a lost update on any raise
    // is observable. Whichever thread wins the establish race, the high-water
    // mark must still climb to the maximum.
    let caps = [4_000usize, 9_000, 2_000, 7_000, 5_000, 9_000, 1_000, 6_000];
    let expected_max = *caps.iter().max().unwrap();

    // Barrier maximizes the chance of a real race on the establish/raise RMW.
    let barrier = Arc::new(Barrier::new(caps.len()));
    // Hold every opened DB + its tempdir alive until after the assertion, so
    // all databases are genuinely open simultaneously.
    let kept: Mutex<Vec<(AletheiaDB, tempfile::TempDir)>> = Mutex::new(Vec::new());

    std::thread::scope(|s| {
        for &cap in &caps {
            let barrier = Arc::clone(&barrier);
            let kept = &kept;
            s.spawn(move || {
                let scratch = tempdir().expect("scratch tempdir");
                let config = AletheiaDBConfig::builder()
                    .wal(
                        WalConfigBuilder::new()
                            .wal_dir(scratch.path().join("wal"))
                            .build(),
                    )
                    .persistence(PersistenceConfig {
                        max_interned_strings: cap,
                        ..Default::default()
                    })
                    .build();
                barrier.wait();
                let db = AletheiaDB::with_unified_config(config).expect("concurrent open");
                kept.lock().expect("kept mutex").push((db, scratch));
            });
        }
    });

    assert_eq!(
        crate::core::GLOBAL_INTERNER.max_capacity(),
        expected_max,
        "concurrent opens must converge the shared interner cap to the MAX of \
             all requested caps ({expected_max})"
    );
    drop(kept);
}

/// WAL-only recovery (no index persistence) bumps edge_id_gen past the
/// highest edge ID seen in the WAL.  This exercises the
/// `if persistence_manager.is_none()` branch at config.rs lines ~468-472:
///
/// ```text
/// if let Some(max_eid) = max_edge_id {
///     db.edge_id_gen.ensure_at_least(max_eid + 1);
/// }
/// ```
#[test]
fn wal_only_recovery_bumps_edge_id_gen() {
    use crate::WriteOps;
    use crate::config::{AletheiaDBConfig, WalConfigBuilder};
    use crate::storage::index_persistence::PersistenceConfig;
    use crate::storage::wal::DurabilityMode;
    use tempfile::tempdir;

    let scratch = tempdir().unwrap();
    let wal_dir = scratch.path().join("wal");

    let make_config = || {
        AletheiaDBConfig::builder()
            .wal(
                WalConfigBuilder::new()
                    .wal_dir(wal_dir.clone())
                    .durability_mode(DurabilityMode::Synchronous)
                    .build(),
            )
            .persistence(PersistenceConfig {
                enabled: false,
                ..PersistenceConfig::default()
            })
            .build()
    };

    // Session 1: create two nodes and an edge; remember the edge ID.
    let recorded_edge_id = {
        let db = AletheiaDB::with_unified_config(make_config()).unwrap();
        let n1 = db
            .create_node("N", crate::PropertyMapBuilder::new().build())
            .unwrap();
        let n2 = db
            .create_node("N", crate::PropertyMapBuilder::new().build())
            .unwrap();
        let eid = db
            .write(|tx| tx.create_edge(n1, n2, "E", crate::PropertyMapBuilder::new().build()))
            .unwrap();
        eid.as_u64()
    };

    // Session 2: WAL-only replay — no persistence manager → enters the
    // `persistence_manager.is_none()` branch → max_edge_id is Some(_) →
    // edge_id_gen.ensure_at_least fires → new edge ID must be > recorded one.
    {
        let db = AletheiaDB::with_unified_config(make_config()).unwrap();
        assert_eq!(db.edge_count(), 1, "edge must be recovered from WAL replay");

        let n1 = db
            .create_node("N", crate::PropertyMapBuilder::new().build())
            .unwrap();
        let n2 = db
            .create_node("N", crate::PropertyMapBuilder::new().build())
            .unwrap();
        let new_eid = db
            .write(|tx| tx.create_edge(n1, n2, "E2", crate::PropertyMapBuilder::new().build()))
            .unwrap();
        assert!(
            new_eid.as_u64() > recorded_edge_id,
            "edge_id_gen must be bumped past the WAL-replayed max edge ID \
                 (got {}, expected > {})",
            new_eid.as_u64(),
            recorded_edge_id,
        );
    }
}

/// Issue #3387: the startup HLC seed must fold restored CLOSED
/// transaction-time ends into the max, not just tx starts -- a closure
/// stamped by a since-cold-migrated superseding version can exceed
/// every restored tx start.
#[test]
fn bootstrap_timestamp_folds_closed_tx_ends() {
    use crate::core::GLOBAL_INTERNER;
    use crate::core::hlc::HybridTimestamp;
    use crate::core::id::{EdgeId, NodeId, VersionId};
    use crate::core::property::PropertyMapBuilder;
    use crate::storage::historical::HistoricalStorage;
    use parking_lot::RwLock;

    let current = CurrentStorage::new();
    let historical = RwLock::new(HistoricalStorage::new());

    let now = crate::core::temporal::time::now().wallclock();
    let node_start = HybridTimestamp::new(now + 3_600_000_000, 0).unwrap(); // now + 1h
    let node_end = HybridTimestamp::new(now + 7_200_000_000, 3).unwrap(); // now + 2h
    let edge_start = HybridTimestamp::new(now + 1_800_000_000, 0).unwrap();
    let edge_end = HybridTimestamp::new(now + 10_800_000_000, 5).unwrap(); // now + 3h (max)

    {
        let mut hist = historical.write();
        let label = GLOBAL_INTERNER.intern("BootstrapFold").unwrap();
        let node_id = NodeId::new(1).unwrap();
        let node_vid = VersionId::new(1).unwrap();
        hist.add_node_version(
            node_id,
            node_vid,
            node_start,
            node_start,
            label,
            PropertyMapBuilder::new().build(),
            false,
        )
        .unwrap();
        hist.close_node_version_transaction_time(node_vid, node_end)
            .unwrap();

        let edge_label = GLOBAL_INTERNER.intern("BOOTSTRAP_FOLD").unwrap();
        let edge_id = EdgeId::new(1).unwrap();
        let edge_vid = VersionId::new(2).unwrap();
        hist.add_edge_version(
            edge_id,
            edge_vid,
            edge_start,
            edge_start,
            edge_label,
            NodeId::new(1).unwrap(),
            NodeId::new(2).unwrap(),
            PropertyMapBuilder::new().build(),
            false,
        )
        .unwrap();
        hist.close_edge_version_transaction_time(edge_vid, edge_end)
            .unwrap();
    }

    let seed = bootstrap_timestamp(&current, &historical);
    assert_eq!(
        seed, edge_end,
        "seed must be the max over restored tx starts AND closed tx ends \
             (here the edge's closed end, incl. its logical component)"
    );
}
