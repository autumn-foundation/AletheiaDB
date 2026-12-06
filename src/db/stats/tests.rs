use super::*;

#[test]
fn durability_mode_tokens_are_stable() {
    assert_eq!(
        durability_mode_token(DurabilityMode::Synchronous),
        "synchronous"
    );
    assert_eq!(
        durability_mode_token(DurabilityMode::Async {
            flush_interval_ms: 10
        }),
        "async"
    );
    assert_eq!(
        durability_mode_token(DurabilityMode::GroupCommit {
            max_delay_ms: 10,
            max_batch_size: 200
        }),
        "group_commit"
    );
    assert_eq!(
        durability_mode_token(DurabilityMode::AsyncBatched {
            max_delay_ms: 10,
            max_batch_size: 200
        }),
        "async_batched"
    );
}

/// WAL counters are `u64`; extreme values must survive JSON
/// serialization without precision loss or sign flips.
#[cfg(feature = "serde")]
#[test]
fn wal_stats_u64_max_survives_json_round_trip() {
    let stats = WalStateStats {
        enabled: true,
        durability_mode: "synchronous".to_string(),
        current_lsn: u64::MAX,
        total_appends: u64::MAX,
        healthy: true,
    };
    let value = serde_json::to_value(&stats).unwrap();
    assert_eq!(value["current_lsn"].as_u64(), Some(u64::MAX));
    assert_eq!(value["total_appends"].as_u64(), Some(u64::MAX));

    // Through text and back: serde_json must keep full u64 precision
    // (arbitrary-precision integer handling, not f64).
    let text = serde_json::to_string(&stats).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed["current_lsn"].as_u64(), Some(u64::MAX));
    assert_eq!(parsed["total_appends"].as_u64(), Some(u64::MAX));
}

/// Disabled cold storage serializes as exactly `{"enabled": false}` —
/// no count keys an LLM could misread as "0 cold versions".
#[cfg(feature = "serde")]
#[test]
fn disabled_cold_storage_serializes_without_count_fields() {
    let value = serde_json::to_value(ColdStorageTierStats {
        enabled: false,
        details: None,
    })
    .unwrap();
    assert_eq!(value, serde_json::json!({ "enabled": false }));
}
