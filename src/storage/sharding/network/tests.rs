use super::*;

fn make_shard_id(id: u16) -> ShardId {
    ShardId::new(id).unwrap()
}

// ============ NetworkError Tests ============

#[test]
fn test_network_error_display() {
    let err = NetworkError::ConnectionFailed {
        shard_id: make_shard_id(0),
        reason: "refused".to_string(),
    };
    assert!(format!("{}", err).contains("refused"));

    let err = NetworkError::Timeout {
        shard_id: make_shard_id(1),
        operation: "query".to_string(),
        duration: Duration::from_secs(30),
    };
    assert!(format!("{}", err).contains("query"));
    assert!(format!("{}", err).contains("timed out"));

    let err = NetworkError::CircuitOpen {
        shard_id: make_shard_id(2),
        remaining: Duration::from_secs(10),
    };
    assert!(format!("{}", err).contains("Circuit breaker"));

    let err = NetworkError::PoolExhausted {
        shard_id: make_shard_id(3),
        max_connections: 10,
    };
    assert!(format!("{}", err).contains("exhausted"));
}

// ============ CircuitBreaker Tests ============

#[test]
fn test_circuit_breaker_initial_state() {
    let cb = CircuitBreaker::new(CircuitBreakerConfig::default());
    assert_eq!(cb.state(), CircuitState::Closed);
    assert!(cb.should_allow());
}

#[test]
fn test_circuit_breaker_opens_on_failures() {
    let config = CircuitBreakerConfig {
        failure_threshold: 3,
        ..Default::default()
    };
    let cb = CircuitBreaker::new(config);

    // Record failures
    cb.record_failure();
    assert_eq!(cb.state(), CircuitState::Closed);

    cb.record_failure();
    assert_eq!(cb.state(), CircuitState::Closed);

    cb.record_failure();
    assert_eq!(cb.state(), CircuitState::Open);
    assert!(!cb.should_allow());
}

#[test]
fn test_circuit_breaker_success_resets_count() {
    let config = CircuitBreakerConfig {
        failure_threshold: 3,
        ..Default::default()
    };
    let cb = CircuitBreaker::new(config);

    cb.record_failure();
    cb.record_failure();
    cb.record_success(); // Should reset

    // These failures shouldn't trigger open
    cb.record_failure();
    cb.record_failure();
    assert_eq!(cb.state(), CircuitState::Closed);

    cb.record_failure(); // Now it should open
    assert_eq!(cb.state(), CircuitState::Open);
}

#[test]
fn test_circuit_breaker_half_open_transition() {
    let config = CircuitBreakerConfig {
        failure_threshold: 1,
        open_duration: Duration::from_millis(10),
        success_threshold: 2,
        ..Default::default()
    };
    let cb = CircuitBreaker::new(config);

    cb.record_failure();
    assert_eq!(cb.state(), CircuitState::Open);

    // Wait for open duration
    std::thread::sleep(Duration::from_millis(20));

    assert_eq!(cb.state(), CircuitState::HalfOpen);
    assert!(cb.should_allow());
}

#[test]
fn test_circuit_breaker_closes_from_half_open() {
    let config = CircuitBreakerConfig {
        failure_threshold: 1,
        open_duration: Duration::from_millis(10),
        success_threshold: 2,
        ..Default::default()
    };
    let cb = CircuitBreaker::new(config);

    cb.record_failure();
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(cb.state(), CircuitState::HalfOpen);

    cb.record_success();
    assert_eq!(cb.state(), CircuitState::HalfOpen);

    cb.record_success();
    assert_eq!(cb.state(), CircuitState::Closed);
}

#[test]
fn test_circuit_breaker_failure_in_half_open() {
    let config = CircuitBreakerConfig {
        failure_threshold: 1,
        open_duration: Duration::from_millis(10),
        success_threshold: 2,
        ..Default::default()
    };
    let cb = CircuitBreaker::new(config);

    cb.record_failure();
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(cb.state(), CircuitState::HalfOpen);

    cb.record_failure();
    assert_eq!(cb.state(), CircuitState::Open);
}

#[test]
fn test_circuit_breaker_reset() {
    let config = CircuitBreakerConfig {
        failure_threshold: 1,
        ..Default::default()
    };
    let cb = CircuitBreaker::new(config);

    cb.record_failure();
    assert_eq!(cb.state(), CircuitState::Open);

    cb.reset();
    assert_eq!(cb.state(), CircuitState::Closed);
    assert!(cb.should_allow());
}

#[test]
fn test_circuit_breaker_remaining_time() {
    let config = CircuitBreakerConfig {
        failure_threshold: 1,
        open_duration: Duration::from_secs(30),
        ..Default::default()
    };
    let cb = CircuitBreaker::new(config);

    assert!(cb.remaining_open_time().is_none());

    cb.record_failure();
    let remaining = cb.remaining_open_time();
    assert!(remaining.is_some());
    assert!(remaining.unwrap() <= Duration::from_secs(30));
}

/// Regression test for issue #3229: lock-inversion deadlock on an open
/// `CircuitBreaker`.
///
/// The bug: three internal `RwLock`s (`state`, `opened_at`, `last_failure`)
/// were held nested in conflicting orders while the breaker was Open:
///
/// * `maybe_transition` held `opened_at.read()` across `state.write()`
///   (opened_at -> state)
/// * `remaining_open_time` held `state.read()` across `opened_at.read()`
///   (state -> opened_at)
/// * `record_failure` (Open branch) wanted `opened_at.write()`
///
/// Under a fair/writer-preferring lock a queued `opened_at` writer blocks
/// new `opened_at` readers, closing a 3-thread cycle that deadlocks the
/// connection pool.
///
/// This test hammers those exact code paths concurrently on a shared,
/// perpetually-Open breaker and asserts that all workers make progress
/// within a watchdog deadline. It is NOT modelled with loom -- loom does
/// not model `RwLock` writer-preference starvation. With the structural
/// fix (no nested `state`+`opened_at` holds) there is no cycle, so it
/// completes near-instantly; against the buggy code the workers wedge and
/// the watchdog fires.
///
/// Honesty note: the *guarantee* is structural (the fix removes the nested
/// holds outright). This test is a probabilistic backstop -- it reproduces
/// the deadlock reliably because the three `CircuitBreaker` locks use
/// `parking_lot::RwLock` (task-fair queuing), but a single scheduling run
/// is not a proof of absence.
#[test]
fn test_circuit_breaker_concurrent_no_deadlock_issue_3229() {
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::thread;

    // open_duration = 0 forces `maybe_transition` to always reach the
    // (previously nested) `state.write()` path while the breaker is Open,
    // maximizing the chance of forming the lock-inversion cycle.
    let config = CircuitBreakerConfig {
        failure_threshold: 1,
        open_duration: Duration::ZERO,
        success_threshold: usize::MAX,
        ..Default::default()
    };
    let cb = Arc::new(CircuitBreaker::new(config));
    // Drive it Open to begin with.
    cb.record_failure();

    const THREADS_PER_ROLE: usize = 5;
    const ITERATIONS: usize = 100_000;
    const NUM_WORKERS: usize = THREADS_PER_ROLE * 3;
    // Generous relative to the fixed version (which finishes in well under
    // a second); long enough to be sure a real deadlock has wedged.
    const WATCHDOG: Duration = Duration::from_secs(20);

    let (tx, rx) = mpsc::channel::<()>();
    let mut handles = Vec::with_capacity(NUM_WORKERS);

    for _ in 0..THREADS_PER_ROLE {
        // Role A: maybe_transition (opened_at.read -> state.write in the bug)
        {
            let cb = Arc::clone(&cb);
            let tx = tx.clone();
            handles.push(thread::spawn(move || {
                for _ in 0..ITERATIONS {
                    let _ = cb.state();
                }
                let _ = tx.send(());
            }));
        }
        // Role B: remaining_open_time (state.read -> opened_at.read in the bug)
        {
            let cb = Arc::clone(&cb);
            let tx = tx.clone();
            handles.push(thread::spawn(move || {
                for _ in 0..ITERATIONS {
                    let _ = cb.remaining_open_time();
                }
                let _ = tx.send(());
            }));
        }
        // Role C: record_failure (wants opened_at.write while Open)
        {
            let cb = Arc::clone(&cb);
            let tx = tx.clone();
            handles.push(thread::spawn(move || {
                for _ in 0..ITERATIONS {
                    cb.record_failure();
                }
                let _ = tx.send(());
            }));
        }
    }
    // Drop the original sender so the channel disconnects once every worker
    // (and its cloned sender) is gone.
    drop(tx);

    let deadline = Instant::now() + WATCHDOG;
    let mut completed = 0usize;
    while completed < NUM_WORKERS {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .unwrap_or(Duration::ZERO);
        match rx.recv_timeout(remaining) {
            Ok(()) => completed += 1,
            Err(RecvTimeoutError::Timeout) => panic!(
                "issue #3229 deadlock: only {completed}/{NUM_WORKERS} circuit-breaker \
                     workers finished within {WATCHDOG:?}; the remaining threads are wedged \
                     in a lock-inversion cycle"
            ),
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    assert_eq!(
        completed, NUM_WORKERS,
        "all circuit-breaker workers should complete without deadlock"
    );

    for h in handles {
        h.join().expect("worker thread panicked");
    }
}

// ============ ConnectionPool Tests ============

#[test]
fn test_pool_creation() {
    let pool: ConnectionPool<MockShardClient> = ConnectionPool::new(
        make_shard_id(0),
        PoolConfig::default(),
        CircuitBreakerConfig::default(),
    );

    assert_eq!(pool.shard_id(), make_shard_id(0));
    assert!(pool.is_available());
    assert_eq!(pool.circuit_state(), CircuitState::Closed);
}

#[test]
fn test_pool_add_and_get() {
    let shard_id = make_shard_id(0);
    let pool: ConnectionPool<MockShardClient> = ConnectionPool::new(
        shard_id,
        PoolConfig::default(),
        CircuitBreakerConfig::default(),
    );

    let client = Arc::new(MockShardClient::new(shard_id));
    pool.add(Arc::clone(&client));

    let conn = pool.get().unwrap();
    assert_eq!(conn.shard_id(), shard_id);
}

#[test]
fn test_pool_circuit_breaker_integration() {
    let shard_id = make_shard_id(0);
    let pool: ConnectionPool<MockShardClient> = ConnectionPool::new(
        shard_id,
        PoolConfig::default(),
        CircuitBreakerConfig {
            failure_threshold: 2,
            ..Default::default()
        },
    );

    let client = Arc::new(MockShardClient::new(shard_id));
    pool.add(client);

    pool.record_failure();
    assert!(pool.is_available());

    pool.record_failure();
    assert!(!pool.is_available());

    let result = pool.get();
    assert!(matches!(result, Err(NetworkError::CircuitOpen { .. })));
}

#[test]
fn test_pool_stats() {
    let shard_id = make_shard_id(0);
    let pool: ConnectionPool<MockShardClient> = ConnectionPool::new(
        shard_id,
        PoolConfig::default(),
        CircuitBreakerConfig::default(),
    );

    let client = Arc::new(MockShardClient::new(shard_id));
    pool.add(client);

    pool.record_success();
    pool.record_success();
    pool.record_failure();

    let stats = pool.stats();
    assert_eq!(stats.total_requests, 3);
    assert_eq!(stats.failed_requests, 1);
    assert!((stats.success_rate() - 0.666).abs() < 0.01);
}

// ============ MockShardClient Tests ============

#[test]
fn test_mock_client_creation() {
    let client = MockShardClient::new(make_shard_id(0));
    assert!(client.is_healthy());
    assert_eq!(client.shard_id(), make_shard_id(0));
}

#[test]
fn test_mock_client_prepare() {
    let client = MockShardClient::new(make_shard_id(0));

    let response = client.prepare(TxId::new(1), &[], None).unwrap();
    assert!(response.ready);
    assert_eq!(client.call_count("prepare"), 1);
}

#[test]
fn test_mock_client_commit() {
    let client = MockShardClient::new(make_shard_id(0));

    let response = client.commit(TxId::new(1), None).unwrap();
    assert!(response.success);
    assert_eq!(client.call_count("commit"), 1);
}

#[test]
fn test_mock_client_abort() {
    let client = MockShardClient::new(make_shard_id(0));

    let response = client.abort(TxId::new(1)).unwrap();
    assert!(response.acknowledged);
    assert_eq!(client.call_count("abort"), 1);
}

#[test]
fn test_mock_client_unhealthy() {
    let client = MockShardClient::new(make_shard_id(0));
    client.set_healthy(false);

    let result = client.prepare(TxId::new(1), &[], None);
    assert!(matches!(result, Err(NetworkError::ShardUnavailable(_))));
}

#[test]
fn test_mock_client_fail_next() {
    let client = MockShardClient::new(make_shard_id(0));

    client.fail_next(NetworkError::Timeout {
        shard_id: make_shard_id(0),
        operation: "test".to_string(),
        duration: Duration::from_secs(30),
    });

    let result = client.prepare(TxId::new(1), &[], None);
    assert!(matches!(result, Err(NetworkError::Timeout { .. })));

    // Next call should succeed
    let result = client.prepare(TxId::new(2), &[], None);
    assert!(result.is_ok());
}

#[test]
fn test_mock_client_custom_responses() {
    let client = MockShardClient::new(make_shard_id(0));

    client.set_prepare_response(PrepareResponse {
        ready: false,
        reason: Some("test".to_string()),
    });

    let response = client.prepare(TxId::new(1), &[], None).unwrap();
    assert!(!response.ready);
    assert_eq!(response.reason, Some("test".to_string()));
}

#[test]
fn test_mock_client_get_state() {
    let client = MockShardClient::new(make_shard_id(0));

    let mut state = ShardState::new(make_shard_id(0));
    state.node_count = 1000;
    client.set_state(state);

    let retrieved = client.get_state().unwrap();
    assert_eq!(retrieved.node_count, 1000);
}

#[test]
fn test_mock_client_migration() {
    let client = MockShardClient::new(make_shard_id(0));

    let batch = MigrationBatch {
        migration_id: 1,
        batch_number: 0,
        is_last: false,
        nodes: vec![NodeData {
            id: NodeId::new(1).unwrap(),
            label: "Person".to_string(),
            properties: vec![],
            valid_from: 0,
            valid_to: None,
        }],
        edges: vec![],
        checksum: 12345,
    };

    let response = client.receive_migration_batch(batch).unwrap();
    assert!(response.accepted);
    assert_eq!(response.nodes_written, 1);
}

#[test]
fn test_mock_client_extract_migration() {
    let client = MockShardClient::new(make_shard_id(0));

    let batch = client
        .extract_migration_batch(1, &["Person".to_string()], 100, 0)
        .unwrap();
    assert!(batch.is_last);
    assert!(batch.nodes.is_empty());
}

#[test]
fn test_mock_client_health_check() {
    let client = MockShardClient::new(make_shard_id(0));

    assert!(client.health_check().is_ok());

    client.set_healthy(false);
    assert!(client.health_check().is_err());
}
