use super::*;

#[test]
fn test_default_is_synchronous() {
    assert_eq!(DurabilityMode::default(), DurabilityMode::Synchronous);
}

#[test]
fn test_async_mode_constructor() {
    let mode = DurabilityMode::async_mode(100);
    assert_eq!(
        mode,
        DurabilityMode::Async {
            flush_interval_ms: 100
        }
    );
}

#[test]
fn test_group_commit_constructor() {
    let mode = DurabilityMode::group_commit(10, 200);
    assert_eq!(
        mode,
        DurabilityMode::GroupCommit {
            max_delay_ms: 10,
            max_batch_size: 200
        }
    );
}

#[test]
fn test_group_commit_default() {
    let mode = DurabilityMode::group_commit_default();
    assert_eq!(
        mode,
        DurabilityMode::GroupCommit {
            max_delay_ms: 2,
            max_batch_size: 200
        }
    );
}

#[test]
fn test_fast() {
    let mode = DurabilityMode::fast();
    assert_eq!(
        mode,
        DurabilityMode::GroupCommit {
            max_delay_ms: 1,
            max_batch_size: 500
        }
    );
}

#[test]
fn test_needs_background_thread() {
    assert!(!DurabilityMode::Synchronous.needs_background_thread());
    assert!(DurabilityMode::async_mode(100).needs_background_thread());
    assert!(DurabilityMode::group_commit_default().needs_background_thread());
}

#[test]
fn test_flush_interval() {
    assert_eq!(DurabilityMode::Synchronous.flush_interval(), None);
    assert_eq!(
        DurabilityMode::async_mode(100).flush_interval(),
        Some(Duration::from_millis(100))
    );
    assert_eq!(
        DurabilityMode::group_commit(10, 200).flush_interval(),
        Some(Duration::from_millis(10))
    );
}

#[test]
fn test_waits_for_durability() {
    assert!(DurabilityMode::Synchronous.waits_for_durability());
    assert!(!DurabilityMode::async_mode(100).waits_for_durability());
    assert!(DurabilityMode::group_commit_default().waits_for_durability());
}

#[test]
fn test_is_acid_durable() {
    assert!(DurabilityMode::Synchronous.is_acid_durable());
    assert!(!DurabilityMode::async_mode(100).is_acid_durable());
    assert!(DurabilityMode::group_commit_default().is_acid_durable());
}

#[test]
fn test_write_options_default() {
    let opts = WriteOptions::default();
    assert!(opts.durability_mode.is_none());
}

#[test]
fn test_write_options_with_durability() {
    let opts = WriteOptions::new().with_durability(DurabilityMode::async_mode(50));
    assert_eq!(
        opts.durability_mode,
        Some(DurabilityMode::Async {
            flush_interval_ms: 50
        })
    );
}

#[test]
fn test_effective_durability_uses_override() {
    let opts = WriteOptions::new().with_durability(DurabilityMode::async_mode(50));
    let effective = opts.effective_durability(DurabilityMode::Synchronous);
    assert_eq!(
        effective,
        DurabilityMode::Async {
            flush_interval_ms: 50
        }
    );
}

#[test]
fn test_effective_durability_uses_default_when_none() {
    let opts = WriteOptions::new();
    let effective = opts.effective_durability(DurabilityMode::Synchronous);
    assert_eq!(effective, DurabilityMode::Synchronous);
}

#[test]
fn test_write_options_bulk_import_preset() {
    let opts = WriteOptions::bulk_import();
    assert!(opts.durability_mode.is_some());
    let mode = opts.durability_mode.unwrap();

    // bulk_import should use Async mode with exact 100ms flush interval
    match mode {
        DurabilityMode::Async { flush_interval_ms } => {
            assert_eq!(
                flush_interval_ms,
                WriteOptions::BULK_IMPORT_FLUSH_INTERVAL_MS,
                "bulk_import preset should use the defined flush interval constant"
            );
        }
        _ => panic!("bulk_import should return Async mode, got {:?}", mode),
    }
}

#[test]
fn test_write_options_critical_preset() {
    let opts = WriteOptions::critical();
    assert!(opts.durability_mode.is_some());
    let mode = opts.durability_mode.unwrap();

    // critical should use Synchronous mode for maximum durability
    assert_eq!(
        mode,
        DurabilityMode::Synchronous,
        "critical should return Synchronous mode"
    );
}

#[test]
fn test_preset_methods_can_chain_with_other_methods() {
    // Test that presets can be further customized if needed
    let opts = WriteOptions::bulk_import();

    // Verify the preset is set
    assert!(opts.durability_mode.is_some());

    // Could be chained with other future WriteOptions fields
    // (currently only durability_mode exists, but this tests API design)
    let effective = opts.effective_durability(DurabilityMode::Synchronous);
    assert!(matches!(effective, DurabilityMode::Async { .. }));
}

#[test]
fn test_async_mode_validated_success() {
    let mode = DurabilityMode::async_mode_validated(100).unwrap();
    assert_eq!(
        mode,
        DurabilityMode::Async {
            flush_interval_ms: 100
        }
    );
}

#[test]
fn test_async_mode_validated_zero_fails() {
    let result = DurabilityMode::async_mode_validated(0);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("flush_interval_ms"));
    assert!(err.to_string().contains("greater than 0"));
}

#[test]
fn test_async_mode_validated_too_large_fails() {
    let result = DurabilityMode::async_mode_validated(60_001);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("flush_interval_ms"));
    assert!(err.to_string().contains("60000ms"));
}

#[test]
fn test_async_mode_validated_boundary_values() {
    // Min valid value
    assert!(DurabilityMode::async_mode_validated(1).is_ok());
    // Max valid value
    assert!(DurabilityMode::async_mode_validated(60_000).is_ok());
}

#[test]
fn test_group_commit_validated_success() {
    let mode = DurabilityMode::group_commit_validated(10, 200).unwrap();
    assert_eq!(
        mode,
        DurabilityMode::GroupCommit {
            max_delay_ms: 10,
            max_batch_size: 200
        }
    );
}

#[test]
fn test_group_commit_validated_zero_delay_fails() {
    let result = DurabilityMode::group_commit_validated(0, 200);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("max_delay_ms"));
    assert!(err.to_string().contains("greater than 0"));
}

#[test]
fn test_group_commit_validated_delay_too_large_fails() {
    let result = DurabilityMode::group_commit_validated(1001, 200);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("max_delay_ms"));
    assert!(err.to_string().contains("1000ms"));
}

#[test]
fn test_group_commit_validated_zero_batch_fails() {
    let result = DurabilityMode::group_commit_validated(10, 0);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("max_batch_size"));
    assert!(err.to_string().contains("greater than 0"));
}

#[test]
fn test_group_commit_validated_batch_too_large_fails() {
    let result = DurabilityMode::group_commit_validated(10, 10_001);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("max_batch_size"));
    assert!(err.to_string().contains("10000"));
}

#[test]
fn test_group_commit_validated_boundary_values() {
    // Min valid values
    assert!(DurabilityMode::group_commit_validated(1, 1).is_ok());
    // Max valid values
    assert!(DurabilityMode::group_commit_validated(1000, 10_000).is_ok());
}

// AsyncBatched mode tests
#[test]
fn test_async_batched_constructor() {
    let mode = DurabilityMode::async_batched_validated(10, 100).unwrap();
    assert!(matches!(
        mode,
        DurabilityMode::AsyncBatched {
            max_delay_ms: 10,
            max_batch_size: 100
        }
    ));
}

#[test]
fn test_async_batched_validation_zero_delay_fails() {
    let result = DurabilityMode::async_batched_validated(0, 200);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("max_delay_ms"));
    assert!(err.to_string().contains("greater than 0"));
}

#[test]
fn test_async_batched_validation_zero_batch_fails() {
    let result = DurabilityMode::async_batched_validated(10, 0);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("max_batch_size"));
    assert!(err.to_string().contains("greater than 0"));
}

#[test]
fn test_async_batched_validation_boundary_values() {
    // Min valid values
    assert!(DurabilityMode::async_batched_validated(1, 1).is_ok());
    // Max valid values
    assert!(DurabilityMode::async_batched_validated(1000, 10_000).is_ok());
    // Just beyond max
    assert!(DurabilityMode::async_batched_validated(1001, 10).is_err());
    assert!(DurabilityMode::async_batched_validated(10, 10_001).is_err());
}

#[test]
fn test_async_batched_default() {
    let mode = DurabilityMode::async_batched_default();
    assert!(matches!(
        mode,
        DurabilityMode::AsyncBatched {
            max_delay_ms: 10,
            max_batch_size: 100
        }
    ));
}

#[test]
fn test_async_batched_needs_background_thread() {
    let mode = DurabilityMode::async_batched_validated(10, 100).unwrap();
    assert!(mode.needs_background_thread());
}

#[test]
fn test_async_batched_does_not_wait_for_durability() {
    let mode = DurabilityMode::async_batched_validated(10, 100).unwrap();
    // Key difference from GroupCommit - AsyncBatched returns immediately!
    assert!(!mode.waits_for_durability());
}

#[test]
fn test_async_batched_not_acid_durable() {
    let mode = DurabilityMode::async_batched_validated(10, 100).unwrap();
    // Eventually durable, but not ACID (data loss window possible)
    assert!(!mode.is_acid_durable());
}

#[test]
fn test_async_batched_flush_interval() {
    let mode = DurabilityMode::async_batched_validated(42, 100).unwrap();
    assert_eq!(mode.flush_interval(), Some(Duration::from_millis(42)));
}
