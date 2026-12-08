use super::*;

#[test]
fn structural_version_ids_are_tagged_and_distinct() {
    let plain = VersionId::new(42).unwrap();
    let structural = VersionId::structural(42).unwrap();
    assert!(!plain.is_structural());
    assert!(structural.is_structural());
    assert_ne!(plain, structural);
    assert_eq!(strip_structural_tag(structural.as_u64()), 42);
    assert_eq!(strip_structural_tag(plain.as_u64()), 42);
    // Minting from an already-tagged sequence does not double-tag.
    assert_eq!(
        VersionId::structural(structural.as_u64()).unwrap(),
        structural
    );
}

#[test]
fn id_generator_reseed_never_enters_structural_range() {
    let generator = IdGenerator::new();
    let structural = VersionId::structural(99).unwrap().as_u64();
    generator.ensure_at_least(structural + 1);
    assert!(generator.current() > structural);
    generator.reset_to(structural + 1);
    assert!(generator.current() > structural);
    let next = generator.next().unwrap();
    assert!(!VersionId::new(next).unwrap().is_structural());
}

/// Issue #3967: a seed in the tag range moves up, never down. A seed that
/// goes down makes the generator give an id that is in use.
#[test]
fn id_generator_tagged_seed_moves_up_not_down() {
    // The highest sequence below the tag, plus 1.
    let full = STRUCTURAL_VERSION_TAG;
    let generator = IdGenerator::new();
    generator.reset_to(full);
    assert_eq!(generator.current(), 1 << 63);
    let generator = IdGenerator::new();
    generator.ensure_at_least(full);
    assert_eq!(generator.current(), 1 << 63);

    // A node id with bit 62 set is valid. Its seed must stay above it.
    let node = STRUCTURAL_VERSION_TAG + 5;
    let generator = IdGenerator::new();
    generator.reset_to(node + 1);
    assert!(generator.current() > node);
}

/// Issue #3967: if no untagged value is above the seed, the generator stops.
#[test]
fn id_generator_tagged_seed_at_top_is_exhausted() {
    let top = (1 << 63) | STRUCTURAL_VERSION_TAG;
    let generator = IdGenerator::new();
    generator.reset_to(top);
    assert!(generator.next().is_err());
    let generator = IdGenerator::new();
    generator.ensure_at_least(top);
    assert!(generator.next().is_err());
}

/// An exhausted generator stays exhausted. It must not wrap to 0.
#[test]
fn id_generator_exhausted_never_wraps() {
    let generator = IdGenerator::new();
    generator.reset_to(MAX_VALID_ID + 1);
    for _ in 0..2_000 {
        assert!(generator.next().is_err());
    }
}

#[test]
fn test_node_id_creation() {
    let id = NodeId::new(42).unwrap();
    assert_eq!(id.as_u64(), 42);
}

#[test]
fn test_edge_id_creation() {
    let id = EdgeId::new(100).unwrap();
    assert_eq!(id.as_u64(), 100);
}

#[test]
fn test_version_id_creation() {
    let id = VersionId::new(1000).unwrap();
    assert_eq!(id.as_u64(), 1000);
}

#[test]
fn test_entity_id_from_node() {
    let node_id = NodeId::new(1).unwrap();
    let entity_id: EntityId = node_id.into();
    assert!(entity_id.is_node());
    assert!(!entity_id.is_edge());
    assert_eq!(entity_id.as_node(), Some(node_id));
    assert_eq!(entity_id.as_edge(), None);
}

#[test]
fn test_entity_id_from_edge() {
    let edge_id = EdgeId::new(2).unwrap();
    let entity_id: EntityId = edge_id.into();
    assert!(!entity_id.is_node());
    assert!(entity_id.is_edge());
    assert_eq!(entity_id.as_edge(), Some(edge_id));
    assert_eq!(entity_id.as_node(), None);
}
#[test]
fn test_id_generator() {
    let generator = IdGenerator::new();
    assert_eq!(generator.next(), Ok(0));
    assert_eq!(generator.next(), Ok(1));
    assert_eq!(generator.next(), Ok(2));
    assert_eq!(generator.current(), 3);
}

#[test]
fn test_id_generator_with_start() {
    let generator = IdGenerator::with_start(100);
    assert_eq!(generator.next(), Ok(100));
    assert_eq!(generator.next(), Ok(101));
}

#[test]
fn test_id_display() {
    let node = NodeId::new(42).unwrap();
    let edge = EdgeId::new(100).unwrap();
    let version = VersionId::new(1000).unwrap();

    assert_eq!(format!("{}", node), "Node(42)");
    assert_eq!(format!("{}", edge), "Edge(100)");
    assert_eq!(format!("{}", version), "Version(1000)");
}

#[test]
fn test_ids_are_distinct_types() {
    // This test ensures that you cannot accidentally use one type where another is expected.
    // This is enforced by the type system, so we just verify we can create different types.
    // Use new_unchecked since we're just testing the type system, not validation.
    let _node = NodeId::new_unchecked(1);
    let _edge = EdgeId::new_unchecked(1);
    let _version = VersionId::new_unchecked(1);

    // The following would fail to compile (which is what we want):
    // fn takes_node_id(_id: NodeId) {}
    // takes_node_id(_edge); // Type error!
}

#[test]
fn test_id_validation_accepts_valid_ids() {
    // Valid IDs should be accepted
    assert!(NodeId::new(0).is_ok());
    assert!(NodeId::new(42).is_ok());
    assert!(NodeId::new(MAX_VALID_ID).is_ok());

    assert!(EdgeId::new(0).is_ok());
    assert!(EdgeId::new(100).is_ok());
    assert!(EdgeId::new(MAX_VALID_ID).is_ok());

    assert!(VersionId::new(0).is_ok());
    assert!(VersionId::new(1000).is_ok());
    assert!(VersionId::new(MAX_VALID_ID).is_ok());
}

#[test]
fn test_id_validation_rejects_out_of_range() {
    // IDs exceeding MAX_VALID_ID should be rejected
    let node_result = NodeId::new(MAX_VALID_ID + 1);
    assert!(node_result.is_err());
    if let Err(StorageError::InvalidId { id, id_type }) = node_result {
        assert_eq!(id, MAX_VALID_ID + 1);
        assert_eq!(id_type, "node");
    } else {
        panic!("Expected InvalidId error");
    }

    let edge_result = EdgeId::new(u64::MAX);
    assert!(edge_result.is_err());
    if let Err(StorageError::InvalidId { id, id_type }) = edge_result {
        assert_eq!(id, u64::MAX);
        assert_eq!(id_type, "edge");
    } else {
        panic!("Expected InvalidId error");
    }

    let version_result = VersionId::new(MAX_VALID_ID + 1000);
    assert!(version_result.is_err());
    if let Err(StorageError::InvalidId { id, id_type }) = version_result {
        assert_eq!(id, MAX_VALID_ID + 1000);
        assert_eq!(id_type, "version");
    } else {
        panic!("Expected InvalidId error");
    }
}

#[test]
fn test_new_unchecked_bypasses_validation() {
    // new_unchecked should create IDs without validation
    // This is for internal use where we know the ID is safe
    let node = NodeId::new_unchecked(42);
    assert_eq!(node.as_u64(), 42);

    let edge = EdgeId::new_unchecked(100);
    assert_eq!(edge.as_u64(), 100);

    let version = VersionId::new_unchecked(1000);
    assert_eq!(version.as_u64(), 1000);

    // Even out-of-range values work with new_unchecked (though they shouldn't be used)
    let _risky_node = NodeId::new_unchecked(u64::MAX);
    let _risky_edge = EdgeId::new_unchecked(u64::MAX);
    let _risky_version = VersionId::new_unchecked(u64::MAX);
}

#[test]
fn test_max_valid_id_constant() {
    // Verify the MAX_VALID_ID constant is set correctly
    assert_eq!(MAX_VALID_ID, u64::MAX - 1000);

    // Verify it leaves room for reserved values
    const { assert!(MAX_VALID_ID < u64::MAX) };
    const { assert!(u64::MAX - MAX_VALID_ID >= 1000) };
}

#[test]
fn test_id_validation_boundary_cases() {
    // Test values around MAX_VALID_ID boundary
    assert!(NodeId::new(MAX_VALID_ID - 1).is_ok());
    assert!(NodeId::new(MAX_VALID_ID).is_ok());
    assert!(NodeId::new(MAX_VALID_ID + 1).is_err());
    assert!(NodeId::new(MAX_VALID_ID + 2).is_err());

    // Same for other ID types
    assert!(EdgeId::new(MAX_VALID_ID - 1).is_ok());
    assert!(EdgeId::new(MAX_VALID_ID).is_ok());
    assert!(EdgeId::new(MAX_VALID_ID + 1).is_err());

    assert!(VersionId::new(MAX_VALID_ID - 1).is_ok());
    assert!(VersionId::new(MAX_VALID_ID).is_ok());
    assert!(VersionId::new(MAX_VALID_ID + 1).is_err());
}

#[test]
fn test_error_message_content() {
    // Verify error messages are properly formatted
    let err = NodeId::new(MAX_VALID_ID + 1).unwrap_err();
    let msg = format!("{}", err);
    assert!(msg.contains("Invalid"));
    assert!(msg.contains("node"));
    assert!(msg.contains("ID"));
    assert!(msg.contains(&(MAX_VALID_ID + 1).to_string()));
    assert!(msg.contains("exceeds maximum"));
    assert!(msg.contains(&MAX_VALID_ID.to_string()));
    assert!(msg.contains("reserved range for internal use"));
}

#[test]
fn test_id_generator_respects_max_valid_id() {
    // Verify ID generators produce valid IDs
    let generator = IdGenerator::new();
    for _ in 0..100 {
        let id = generator.next().expect("Generator should produce valid ID");
        assert!(
            NodeId::new(id).is_ok(),
            "Generator produced invalid ID: {}",
            id
        );
    }

    // Test generator starting near the limit
    let generator = IdGenerator::with_start(MAX_VALID_ID - 10);
    for _ in 0..10 {
        let id = generator
            .next()
            .expect("Generator near limit should produce valid ID");
        assert!(
            NodeId::new(id).is_ok(),
            "Generator near limit produced invalid ID: {}",
            id
        );
    }

    // Note: After MAX_VALID_ID, generator would produce invalid IDs.
    // In practice, this would require ~18 quintillion operations,
    // which is unrealistic for a single database instance.
}

#[test]
fn test_id_generator_returns_error_on_overflow() {
    // Verify generator returns error when exceeding MAX_VALID_ID
    let generator = IdGenerator::with_start(MAX_VALID_ID);
    assert!(generator.next().is_ok()); // This should be OK (at MAX_VALID_ID)
    assert!(generator.next().is_err()); // This should error (exceeds MAX_VALID_ID)

    // Verify error type
    let err = generator.next().unwrap_err();
    assert!(matches!(
        err,
        StorageError::InvalidId {
            id_type: "generated",
            ..
        }
    ));
}

#[test]
fn test_id_validation_performance() {
    // Verify validation overhead is negligible
    // This is a simple smoke test - proper benchmarking should use criterion
    use std::time::Instant;

    let iterations = 1_000_000;

    // Time validated creation
    let start = Instant::now();
    for i in 0..iterations {
        let _ = NodeId::new(i);
    }
    let validated_duration = start.elapsed();

    // Time unchecked creation (for comparison)
    let start = Instant::now();
    for i in 0..iterations {
        let _ = NodeId::new_unchecked(i);
    }
    let unchecked_duration = start.elapsed();

    // Print results for manual inspection (not asserted in test)
    println!("\nID Validation Performance (1M iterations):");
    println!(
        "  Validated:  {:?} ({} ns/op)",
        validated_duration,
        validated_duration.as_nanos() / iterations as u128
    );
    println!(
        "  Unchecked:  {:?} ({} ns/op)",
        unchecked_duration,
        unchecked_duration.as_nanos() / iterations as u128
    );
    println!(
        "  Overhead:   {:?}",
        validated_duration.saturating_sub(unchecked_duration)
    );

    // Validation should add minimal overhead (< 2ns per operation on modern hardware)
    // We don't assert this in the test since it's hardware-dependent
}

#[test]
fn test_id_generator_concurrent_near_limit() {
    use std::collections::HashSet;
    use std::sync::Arc;
    use std::thread;

    // Start generator 20 IDs before the limit
    let ids_before_limit = 20u64;
    let generator = Arc::new(IdGenerator::with_start(MAX_VALID_ID - ids_before_limit + 1));

    // Spawn 10 threads, each trying to generate 5 IDs
    let num_threads = 10;
    let ids_per_thread = 5;
    let total_attempts = num_threads * ids_per_thread;

    let handles: Vec<_> = (0..num_threads)
        .map(|_| {
            let gen_clone = Arc::clone(&generator);
            thread::spawn(move || {
                let mut results = Vec::new();
                for _ in 0..ids_per_thread {
                    results.push(gen_clone.next());
                }
                results
            })
        })
        .collect();

    // Collect all results
    let mut all_results = Vec::new();
    for handle in handles {
        let thread_results = handle.join().expect("Thread panicked");
        all_results.extend(thread_results);
    }

    // Verify results
    let mut successful_ids = HashSet::new();
    let mut error_count = 0;

    for result in all_results {
        match result {
            Ok(id) => {
                // Verify ID is valid
                assert!(
                    id <= MAX_VALID_ID,
                    "Generated ID {} exceeds MAX_VALID_ID",
                    id
                );
                // Verify no duplicates (critical for concurrency correctness)
                assert!(successful_ids.insert(id), "Duplicate ID generated: {}", id);
            }
            Err(e) => {
                // Verify error is the expected overflow error
                assert!(
                    matches!(
                        e,
                        StorageError::InvalidId {
                            id_type: "generated",
                            ..
                        }
                    ),
                    "Unexpected error type: {:?}",
                    e
                );
                error_count += 1;
            }
        }
    }

    // We started with 20 IDs available (MAX_VALID_ID - start + 1 = 20)
    // So exactly 20 should succeed and the rest should fail
    assert_eq!(
        successful_ids.len(),
        ids_before_limit as usize,
        "Expected exactly {} successful ID generations",
        ids_before_limit
    );
    assert_eq!(
        error_count,
        total_attempts - ids_before_limit as usize,
        "Expected {} errors when exceeding limit",
        total_attempts - ids_before_limit as usize
    );

    // Verify all successful IDs are in the expected range
    for id in &successful_ids {
        assert!(
            *id > MAX_VALID_ID - ids_before_limit && *id <= MAX_VALID_ID,
            "ID {} outside expected range [{}, {}]",
            id,
            MAX_VALID_ID - ids_before_limit + 1,
            MAX_VALID_ID
        );
    }

    println!("\nConcurrent ID Generation Test Results:");
    println!("  Threads: {}", num_threads);
    println!("  Attempts per thread: {}", ids_per_thread);
    println!("  Total attempts: {}", total_attempts);
    println!("  Successful: {} (no duplicates)", successful_ids.len());
    println!("  Errors: {}", error_count);
    println!(
        "  ID range: {} - {}",
        successful_ids.iter().min().unwrap(),
        successful_ids.iter().max().unwrap()
    );
}

#[test]
fn test_id_generator_concurrent_uniqueness() {
    use std::collections::HashSet;
    use std::sync::Arc;
    use std::thread;

    // Create a shared ID generator
    let generator = Arc::new(IdGenerator::new());

    // Spawn many threads to generate IDs concurrently
    let num_threads = 20;
    let ids_per_thread = 1000;
    let total_ids = num_threads * ids_per_thread;

    let handles: Vec<_> = (0..num_threads)
        .map(|thread_id| {
            let gen_clone = Arc::clone(&generator);
            thread::spawn(move || {
                let mut thread_ids = Vec::with_capacity(ids_per_thread);
                for _ in 0..ids_per_thread {
                    match gen_clone.next() {
                        Ok(id) => thread_ids.push(id),
                        Err(e) => panic!("Thread {} failed to generate ID: {:?}", thread_id, e),
                    }
                }
                thread_ids
            })
        })
        .collect();

    // Collect all IDs from all threads
    let mut all_ids = Vec::with_capacity(total_ids);
    for handle in handles {
        let thread_ids = handle.join().expect("Thread panicked");
        all_ids.extend(thread_ids);
    }

    // Verify we got the expected number of IDs
    assert_eq!(
        all_ids.len(),
        total_ids,
        "Expected {} IDs but got {}",
        total_ids,
        all_ids.len()
    );

    // CRITICAL: Verify all IDs are unique (no duplicates)
    let unique_ids: HashSet<_> = all_ids.iter().copied().collect();
    assert_eq!(
        unique_ids.len(),
        all_ids.len(),
        "Found {} duplicate IDs! All IDs must be unique.",
        all_ids.len() - unique_ids.len()
    );

    // Verify IDs are in valid range
    for id in &all_ids {
        assert!(
            *id < total_ids as u64,
            "ID {} is unexpectedly large (expected < {})",
            id,
            total_ids
        );
    }

    // Verify IDs form a contiguous sequence from 0 to total_ids-1
    let mut sorted_ids = all_ids.clone();
    sorted_ids.sort_unstable();
    for (i, id) in sorted_ids.iter().enumerate() {
        assert_eq!(
            *id, i as u64,
            "Expected ID {} at position {} but found {}",
            i, i, id
        );
    }

    println!("\nConcurrent ID Uniqueness Test Results:");
    println!("  Threads: {}", num_threads);
    println!("  IDs per thread: {}", ids_per_thread);
    println!("  Total IDs generated: {}", all_ids.len());
    println!("  Unique IDs: {}", unique_ids.len());
    println!("  Duplicates: 0 ✓");
    println!("  ID range: 0 - {}", sorted_ids.last().unwrap());
}

#[test]
fn test_current_approximate_basic() {
    // Test basic functionality of current_approximate()
    let generator = IdGenerator::new();

    // Initial value should be 0
    assert_eq!(generator.current_approximate(), 0);

    // Generate some IDs
    assert_eq!(generator.next(), Ok(0));
    assert_eq!(generator.next(), Ok(1));
    assert_eq!(generator.next(), Ok(2));

    // current_approximate() should return a value close to current()
    let approximate = generator.current_approximate();
    let exact = generator.current();

    // Approximate should be close to exact (within reasonable bounds)
    // Due to relaxed ordering, it might be slightly behind
    assert!(
        approximate <= exact,
        "Approximate {} should be <= exact {}",
        approximate,
        exact
    );
}

#[test]
fn test_current_approximate_with_start() {
    // Test current_approximate() with non-zero start value
    let generator = IdGenerator::with_start(100);

    assert_eq!(generator.current_approximate(), 100);
    assert_eq!(generator.next(), Ok(100));
    assert_eq!(generator.next(), Ok(101));

    let approximate = generator.current_approximate();
    assert!(approximate >= 100, "Should be at least the start value");
    assert!(approximate <= 102, "Should not exceed current value");
}

#[test]
fn test_current_approximate_is_non_blocking() {
    use std::sync::Arc;
    use std::thread;

    // Verify current_approximate() can be called concurrently without blocking
    let generator = Arc::new(IdGenerator::new());
    let num_threads = 10;
    let reads_per_thread = 10000;

    let handles: Vec<_> = (0..num_threads)
        .map(|_| {
            let gen_clone = Arc::clone(&generator);
            thread::spawn(move || {
                // Rapidly call current_approximate() - should never block
                for _ in 0..reads_per_thread {
                    let _ = gen_clone.current_approximate();
                }
            })
        })
        .collect();

    // All threads should complete without blocking
    for handle in handles {
        handle.join().expect("Thread should not panic");
    }
}

#[test]
fn test_current_approximate_concurrent_with_writes() {
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    // Test that current_approximate() works correctly when IDs are being generated
    let generator = Arc::new(IdGenerator::new());

    // Spawn writer threads
    let writer_handles: Vec<_> = (0..5)
        .map(|_| {
            let gen_clone = Arc::clone(&generator);
            thread::spawn(move || {
                for _ in 0..1000 {
                    let _ = gen_clone.next();
                    thread::sleep(Duration::from_micros(1));
                }
            })
        })
        .collect();

    // Spawn reader threads using current_approximate()
    let reader_handles: Vec<_> = (0..5)
        .map(|_| {
            let gen_clone = Arc::clone(&generator);
            thread::spawn(move || {
                let mut readings = Vec::new();
                for _ in 0..1000 {
                    readings.push(gen_clone.current_approximate());
                    thread::sleep(Duration::from_micros(1));
                }
                readings
            })
        })
        .collect();

    // Wait for all threads
    for handle in writer_handles {
        handle.join().expect("Writer thread should not panic");
    }

    let mut all_readings = Vec::new();
    for handle in reader_handles {
        let readings = handle.join().expect("Reader thread should not panic");
        all_readings.extend(readings);
    }

    // Verify all readings are reasonable (non-decreasing trend overall)
    // Note: Individual readings might not be monotonic due to relaxed ordering,
    // but the general trend should be increasing
    let first_reading = all_readings[0];
    let last_reading = all_readings[all_readings.len() - 1];
    assert!(
        last_reading >= first_reading,
        "Last reading {} should be >= first reading {}",
        last_reading,
        first_reading
    );
}

#[test]
fn test_current_approximate_vs_current_consistency() {
    // Test that current_approximate() and current() return related values
    let generator = IdGenerator::new();

    for i in 0..100 {
        let _ = generator.next();

        let approximate = generator.current_approximate();
        let exact = generator.current();

        // Approximate should never exceed exact
        assert!(
            approximate <= exact,
            "At iteration {}: approximate {} should be <= exact {}",
            i,
            approximate,
            exact
        );

        // In a single-threaded context, `approximate` should always equal `exact` because
        // the call to `next()` is sequenced-before `current_approximate()`.
        // Relaxed ordering only affects cross-thread visibility, not same-thread ordering.
        assert_eq!(
            approximate, exact,
            "At iteration {}: approximate {} should be equal to exact {}",
            i, approximate, exact
        );
    }
}

#[test]
fn test_current_approximate_performance_characteristic() {
    use std::hint::black_box;
    use std::time::Instant;

    let generator = IdGenerator::new();
    let iterations = 1_000_000;

    // Warm up
    for _ in 0..1000 {
        black_box(generator.current_approximate());
        black_box(generator.current());
    }

    // Benchmark current_approximate()
    let start = Instant::now();
    for _ in 0..iterations {
        black_box(generator.current_approximate());
    }
    let approximate_duration = start.elapsed();

    // Benchmark current()
    let start = Instant::now();
    for _ in 0..iterations {
        black_box(generator.current());
    }
    let current_duration = start.elapsed();

    let approx_ns = approximate_duration.as_nanos() / iterations as u128;
    let current_ns = current_duration.as_nanos() / iterations as u128;

    println!("\nPerformance Comparison ({} iterations):", iterations);
    println!("  current_approximate(): {} ns/op", approx_ns);
    println!("  current():             {} ns/op", current_ns);
    if current_ns > 0 && approx_ns > 0 {
        println!(
            "  Speedup:               {:.2}x",
            current_ns as f64 / approx_ns as f64
        );
    }

    // Note: Precise performance testing should be done with criterion benchmarks,
    // not unit tests. This test just verifies the method works and prints timing info.
    // On most hardware, current_approximate() should be comparable or faster due to
    // relaxed ordering, but we don't assert this here due to timing variance in tests.
}
