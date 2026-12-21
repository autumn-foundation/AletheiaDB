use super::*;

#[test]
fn test_intern_same_string() {
    let interner = StringInterner::new();

    let id1 = interner.intern("hello").unwrap();
    let id2 = interner.intern("hello").unwrap();

    assert_eq!(id1, id2, "Same string should get same ID");
}

#[test]
fn test_intern_different_strings() {
    let interner = StringInterner::new();

    let id1 = interner.intern("hello").unwrap();
    let id2 = interner.intern("world").unwrap();

    assert_ne!(id1, id2, "Different strings should get different IDs");
}

#[test]
#[allow(deprecated)]
fn test_resolve() {
    let interner = StringInterner::new();

    let id = interner.intern("test").unwrap();
    let resolved = interner.resolve(id).expect("Should resolve");

    assert_eq!(resolved.as_ref(), "test");
}

#[test]
#[allow(deprecated)]
fn test_resolve_invalid_id() {
    let interner = StringInterner::new();

    let invalid_id = InternedString::from_raw(999);
    assert!(interner.resolve(invalid_id).is_none());
}

#[test]
fn test_contains() {
    let interner = StringInterner::new();

    assert!(!interner.contains("test"));

    interner.intern("test").unwrap();

    assert!(interner.contains("test"));
    assert!(!interner.contains("other"));
}

#[test]
fn test_get_id() {
    let interner = StringInterner::new();

    assert_eq!(interner.get_id("test"), None);

    let id = interner.intern("test").unwrap();

    assert_eq!(interner.get_id("test"), Some(id));
}

#[test]
fn test_len() {
    let interner = StringInterner::new();

    assert_eq!(interner.len(), 0);
    assert!(interner.is_empty());

    interner.intern("a").unwrap();
    interner.intern("b").unwrap();
    interner.intern("a").unwrap(); // Duplicate, shouldn't increase count

    assert_eq!(interner.len(), 2);
    assert!(!interner.is_empty());
}

#[test]
#[allow(deprecated)]
fn test_clear() {
    let interner = StringInterner::new();

    let id = interner.intern("test").unwrap();
    assert!(interner.resolve(id).is_some());

    interner.clear();

    assert_eq!(interner.len(), 0);
    assert!(interner.resolve(id).is_none());
}

#[test]
fn test_concurrent_interning() {
    use std::thread;

    let interner = Arc::new(StringInterner::new());
    let mut handles = vec![];

    // Spawn 10 threads, each interning the same strings
    for _ in 0..10 {
        let interner_clone = Arc::clone(&interner);
        let handle = thread::spawn(move || {
            let id1 = interner_clone.intern("concurrent").unwrap();
            let id2 = interner_clone.intern("test").unwrap();
            (id1, id2)
        });
        handles.push(handle);
    }

    // Collect all results
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();

    // All threads should have gotten the same IDs
    let (first_id1, first_id2) = results[0];
    for (id1, id2) in results.iter().skip(1) {
        assert_eq!(*id1, first_id1);
        assert_eq!(*id2, first_id2);
    }

    // Should only have 2 unique strings
    assert_eq!(interner.len(), 2);
}

#[test]
fn test_interned_string_size() {
    use std::mem::size_of;

    // InternedString should be just 4 bytes (u32)
    assert_eq!(size_of::<InternedString>(), 4);

    // Compare to a String which is 24 bytes
    assert_eq!(size_of::<String>(), 24);

    // This demonstrates the memory savings
    println!("InternedString: {} bytes", size_of::<InternedString>());
    println!("String: {} bytes", size_of::<String>());
}

#[test]
#[allow(deprecated)]
fn test_global_interner() {
    let id1 = GLOBAL_INTERNER.intern("global").unwrap();
    let id2 = GLOBAL_INTERNER.intern("global").unwrap();

    assert_eq!(id1, id2);

    let resolved = GLOBAL_INTERNER.resolve(id1).unwrap();
    assert_eq!(resolved.as_ref(), "global");
}

#[test]
fn test_resolve_with_basic() {
    let interner = StringInterner::new();
    let id = interner.intern("hello").unwrap();

    // Test basic access
    let result = interner.resolve_with(id, |s| {
        assert_eq!(s, "hello");
        s.len()
    });

    assert_eq!(result, Some(5));
}

#[test]
fn test_resolve_with_invalid_id() {
    let interner = StringInterner::new();
    let invalid_id = InternedString::from_raw(999);

    let result = interner.resolve_with(invalid_id, |s| s.len());
    assert_eq!(result, None);
}

#[test]
fn test_resolve_with_return_types() {
    let interner = StringInterner::new();
    let id = interner.intern("test string").unwrap();

    // Return usize
    let len = interner.resolve_with(id, |s| s.len()).unwrap();
    assert_eq!(len, 11);

    // Return String
    let uppercase = interner.resolve_with(id, |s| s.to_uppercase()).unwrap();
    assert_eq!(uppercase, "TEST STRING");

    // Return bool
    let contains = interner.resolve_with(id, |s| s.contains("test")).unwrap();
    assert!(contains);

    // Return Vec (must own the data since it outlives the callback)
    let words: Vec<String> = interner
        .resolve_with(id, |s| {
            s.split_whitespace().map(|w| w.to_string()).collect()
        })
        .unwrap();
    assert_eq!(words, vec!["test", "string"]);
}

#[test]
#[allow(deprecated)]
fn test_resolve_with_no_arc_clone() {
    let interner = StringInterner::new();
    let id = interner.intern("performance test").unwrap();

    // Get a baseline Arc to check the strong count.
    // We don't hardcode the count because DashMap's internal structure may vary.
    let s_arc = interner.resolve(id).unwrap();
    let baseline_count = Arc::strong_count(&s_arc);

    // This test verifies that resolve_with works without cloning by checking the refcount.
    let mut call_count = 0;
    let result = interner.resolve_with(id, |s| {
        call_count += 1;
        // The count should not increase during the callback.
        assert_eq!(Arc::strong_count(&s_arc), baseline_count);
        s.to_string()
    });

    // The count should remain unchanged after the call.
    assert_eq!(Arc::strong_count(&s_arc), baseline_count);
    assert_eq!(result, Some("performance test".to_string()));
    assert_eq!(call_count, 1);
}

#[test]
fn test_resolve_with_concurrent() {
    use std::thread;

    let interner = Arc::new(StringInterner::new());
    let id = interner.intern("concurrent").unwrap();

    // Spawn 10 threads using a scope to ensure they all complete.
    let results: Vec<String> = thread::scope(|s| {
        let mut handles = Vec::new();
        for i in 0..10 {
            let interner_clone = Arc::clone(&interner);
            handles.push(s.spawn(move || {
                interner_clone
                    .resolve_with(id, |s| {
                        assert_eq!(s, "concurrent");
                        format!("{}-{}", s, i)
                    })
                    .unwrap()
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    // Verify each thread got the correct result
    for (i, result) in results.iter().enumerate() {
        assert_eq!(result, &format!("concurrent-{}", i));
    }
}

#[test]
#[allow(deprecated)]
fn test_resolve_with_vs_resolve_equivalence() {
    let interner = StringInterner::new();
    let id = interner.intern("equivalence test").unwrap();

    // Both methods should give the same string content
    let via_resolve_with = interner.resolve_with(id, |s| s.to_string()).unwrap();
    let via_resolve = interner.resolve(id).unwrap();

    assert_eq!(via_resolve_with, via_resolve.as_ref());
}

#[test]
fn test_resolve_with_empty_string() {
    let interner = StringInterner::new();
    let id = interner.intern("").unwrap();

    let len = interner.resolve_with(id, |s| s.len()).unwrap();
    assert_eq!(len, 0);

    let is_empty = interner.resolve_with(id, |s| s.is_empty()).unwrap();
    assert!(is_empty);
}

#[test]
fn test_resolve_with_panic_safety() {
    let interner = StringInterner::new();
    let id = interner.intern("panic test").unwrap();

    // Verify the interner works before panic
    let before = interner.resolve_with(id, |s| s.to_string()).unwrap();
    assert_eq!(before, "panic test");

    // Cause a panic in the callback
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        interner.resolve_with(id, |_s| {
            panic!("intentional panic in callback");
        })
    }));

    // The panic should be caught
    assert!(result.is_err());

    // Verify the interner is still usable after the panic
    // The DashMap entry guard should have been properly dropped
    let after = interner.resolve_with(id, |s| s.to_string()).unwrap();
    assert_eq!(after, "panic test");

    // Verify we can still intern new strings
    let new_id = interner.intern("after panic").unwrap();
    let new_str = interner.resolve_with(new_id, |s| s.to_string()).unwrap();
    assert_eq!(new_str, "after panic");
}

// ========== New Concurrency & Error Handling Tests for Coverage ==========

#[test]
fn test_intern_capacity_exceeded_error() -> crate::core::error::Result<()> {
    let interner = StringInterner::with_max_capacity(10);

    // Intern 10 strings - should all succeed
    for i in 0..10 {
        interner.intern(format!("string_{}", i))?;
    }

    assert_eq!(interner.len(), 10);

    // 11th string should fail with CapacityExceeded error
    let result = interner.intern("overflow");
    assert!(result.is_err());

    let err = result.unwrap_err();
    assert!(
        matches!(
            err,
            crate::core::error::Error::Storage(
                crate::core::error::StorageError::CapacityExceeded { .. }
            )
        ),
        "Expected CapacityExceeded error, got: {:?}",
        err
    );

    // Should still have exactly 10 strings
    assert_eq!(interner.len(), 10);

    // The failed string should not be in the interner
    assert!(!interner.contains("overflow"));

    Ok(())
}

#[test]
fn test_default_max_interned_strings_is_ten_million() {
    // Regression (configurable interner cap): the default cap was raised
    // from 100_000 to 10_000_000 so a legitimately large dataset does not
    // hit the cap during normal operation.
    assert_eq!(DEFAULT_MAX_INTERNED_STRINGS, 10_000_000);
}

#[test]
fn test_set_max_capacity_raises_and_lowers_bound() {
    // A fresh interner honors a raised cap set at runtime, and a lowered cap
    // refuses new interns past the lower bound without evicting existing ones.
    let interner = StringInterner::with_max_capacity(2);
    assert_eq!(interner.max_capacity(), 2);

    interner.intern("a").unwrap();
    interner.intern("b").unwrap();
    // At the cap: the third intern fails.
    assert!(interner.intern("c").is_err());

    // Raise the cap: interning now proceeds past the old bound.
    interner.set_max_capacity(10);
    assert_eq!(interner.max_capacity(), 10);
    let id_c = interner.intern("c").unwrap();
    assert_eq!(
        id_c.as_u32(),
        2,
        "existing ids are untouched by a raised cap"
    );

    // Lower the cap below the current size: existing strings resolve, new
    // ones are refused.
    interner.set_max_capacity(3);
    assert_eq!(interner.get_id("a").unwrap().as_u32(), 0);
    assert!(interner.intern("d").is_err());
}

#[test]
fn test_intern_concurrent_capacity_race() {
    use std::sync::{Arc, Barrier};
    use std::thread;

    let interner = Arc::new(StringInterner::with_max_capacity(100));
    let barrier = Arc::new(Barrier::new(10));
    let mut handles = vec![];

    // Spawn 10 threads, each trying to intern 20 unique strings (200 total attempts)
    for thread_id in 0..10 {
        let interner = Arc::clone(&interner);
        let barrier = Arc::clone(&barrier);

        let handle = thread::spawn(move || {
            barrier.wait(); // Synchronize all threads

            let mut success_count = 0;
            for i in 0..20 {
                let string = format!("thread_{}_string_{}", thread_id, i);
                if interner.intern(&string).is_ok() {
                    success_count += 1;
                }
            }
            success_count
        });
        handles.push(handle);
    }

    // Collect results
    let total_successes: usize = handles
        .into_iter()
        .map(|h: std::thread::JoinHandle<usize>| h.join().unwrap())
        .sum();

    // Exactly 100 successful interns is guaranteed by atomic operations:
    // - fetch_add(1, Ordering::Relaxed) atomically reserves an ID
    // - If ID >= max_capacity, intern() returns error and undoes reservation
    // - This ensures exactly `max_capacity` successful interns, no more, no less
    assert_eq!(total_successes, 100);
    assert_eq!(interner.len(), 100);
}

#[test]
fn test_concurrent_intern_same_string_deduplication() {
    use std::sync::Arc;
    use std::thread;

    let interner = Arc::new(StringInterner::new());
    let mut handles = vec![];

    // 100 threads all trying to intern the same string "concurrent"
    for _ in 0..100 {
        let interner = Arc::clone(&interner);
        let handle = thread::spawn(move || interner.intern("concurrent").unwrap());
        handles.push(handle);
    }

    // Collect all IDs
    let ids: Vec<_> = handles
        .into_iter()
        .map(|h: std::thread::JoinHandle<InternedString>| h.join().unwrap())
        .collect();

    // All IDs should be identical (deduplication)
    let first_id = ids[0];
    for id in &ids[1..] {
        assert_eq!(*id, first_id);
    }

    // Should only have 1 unique string
    assert_eq!(interner.len(), 1);
}

// ========== Tests for warm_common_strings() ==========

#[test]
fn test_warm_common_strings_basic() {
    let interner = StringInterner::new();

    // Before warming, interner should be empty
    assert_eq!(interner.len(), 0);

    // Warm common strings
    interner.warm_common_strings();

    // After warming, common strings should be interned
    assert!(!interner.is_empty());

    // Verify all common strings are present
    for s in COMMON_STRINGS {
        assert!(
            interner.contains(s),
            "Common string '{}' should be interned after warming",
            s
        );
    }

    // Should have exactly the number of common strings
    assert_eq!(interner.len(), COMMON_STRINGS.len());
}

#[test]
fn test_warm_common_strings_idempotent() {
    let interner = StringInterner::new();

    // First warming
    interner.warm_common_strings();
    let len_after_first = interner.len();

    // Get IDs of some common strings
    let id_name_1 = interner.get_id("name").unwrap();
    let id_type_1 = interner.get_id("type").unwrap();

    // Second warming should not change anything
    interner.warm_common_strings();
    let len_after_second = interner.len();

    // Length should be the same
    assert_eq!(len_after_first, len_after_second);

    // IDs should be the same
    let id_name_2 = interner.get_id("name").unwrap();
    let id_type_2 = interner.get_id("type").unwrap();

    assert_eq!(id_name_1, id_name_2);
    assert_eq!(id_type_1, id_type_2);
}

#[test]
fn test_warm_common_strings_no_allocation_on_subsequent_access() {
    let interner = StringInterner::new();

    // Warm common strings
    interner.warm_common_strings();

    // Subsequent intern calls should return existing IDs without allocation
    let id_before = interner.get_id("name").unwrap();
    let id_after = interner.intern("name").unwrap();

    assert_eq!(id_before, id_after);

    // Length shouldn't change
    let expected_len = interner.len();
    interner.intern("type").unwrap();
    interner.intern("label").unwrap();
    assert_eq!(interner.len(), expected_len);
}

#[test]
fn test_warm_common_strings_sequential_ids() {
    let interner = StringInterner::new();

    // Warm common strings
    interner.warm_common_strings();

    // Common strings should get sequential IDs starting from 0
    let mut ids: Vec<_> = COMMON_STRINGS
        .iter()
        .map(|s| interner.get_id(s).unwrap().as_u32())
        .collect();

    ids.sort();

    // IDs should be 0, 1, 2, ..., n-1
    for (i, id) in ids.iter().enumerate() {
        assert_eq!(*id, i as u32);
    }
}

#[test]
#[allow(deprecated)]
fn test_warm_common_strings_with_existing_data() {
    let interner = StringInterner::new();

    // Intern some strings before warming
    let existing_id = interner.intern("existing").unwrap();

    // Warm common strings
    interner.warm_common_strings();

    // Existing ID should still be valid
    assert_eq!(interner.resolve(existing_id).unwrap().as_ref(), "existing");

    // New common strings should also be present
    assert!(interner.contains("name"));
    assert!(interner.contains("type"));

    // Total should be 1 (existing) + 10 (common strings)
    assert_eq!(interner.len(), 11);
}

#[test]
fn test_warm_common_strings_concurrent() {
    use std::sync::Arc;
    use std::thread;

    let interner = Arc::new(StringInterner::new());

    // Spawn multiple threads that all call warm_common_strings
    let mut handles = vec![];
    for _ in 0..10 {
        let interner_clone = Arc::clone(&interner);
        let handle = thread::spawn(move || {
            interner_clone.warm_common_strings();
        });
        handles.push(handle);
    }

    // Wait for all threads
    for handle in handles {
        handle.join().unwrap();
    }

    // Should still have exactly the common strings count (no duplicates)
    assert_eq!(interner.len(), COMMON_STRINGS.len());

    // All common strings should be present
    for s in COMMON_STRINGS {
        assert!(interner.contains(s));
    }
}

#[test]
fn test_warm_common_strings_performance_benefit() {
    let interner = StringInterner::new();

    // Warm common strings
    interner.warm_common_strings();

    // This test verifies that warmed strings are already in the fast path
    // by checking they can be retrieved without error
    for s in COMMON_STRINGS {
        // get_id uses the fast path (no allocation)
        let id = interner.get_id(s);
        assert!(id.is_some(), "String '{}' should be pre-interned", s);

        // intern should also be fast (returns existing ID)
        let id_from_intern = interner.intern(s).unwrap();
        assert_eq!(id.unwrap(), id_from_intern);
    }
}

#[test]
fn test_global_interner_automatically_warmed() {
    // GLOBAL_INTERNER should be automatically warmed at initialization
    // All common strings should already be present in the global interner
    for s in COMMON_STRINGS {
        assert!(
            GLOBAL_INTERNER.contains(s),
            "Global interner should have '{}' pre-warmed",
            s
        );
    }

    // The global interner should have at least the common strings
    // (might have more if other tests have used it)
    assert!(
        GLOBAL_INTERNER.len() >= COMMON_STRINGS.len(),
        "Global interner should have at least {} strings, has {}",
        COMMON_STRINGS.len(),
        GLOBAL_INTERNER.len()
    );
}

#[test]
fn test_display_impl() {
    // Test successful resolution via GLOBAL_INTERNER
    let s = "display_test_string";
    let id = GLOBAL_INTERNER.intern(s).unwrap();
    assert_eq!(format!("{}", id), s);

    // Test fallback (ID not in GLOBAL_INTERNER)
    // We assume 1 billion is not used yet
    let raw_id = 1_000_000_000;
    let id = InternedString::from_raw(raw_id);
    assert_eq!(format!("{}", id), format!("Interned({})", raw_id));
}

/// A writer descheduled between reserving an ID and publishing it must not
/// make `get_all_strings` panic: it waits for the slot, however many times it
/// has to yield first. (The old 100k-spin budget ran out in well under the
/// 200 ms stall below and panicked with "Deadlock detected", seen on a
/// macOS CI runner in `tests/havoc_interner.rs`.)
#[test]
fn get_all_strings_waits_out_a_stalled_writer() {
    let interner = Arc::new(StringInterner::new());
    let base = interner.get_all_strings().len();
    // Reserve the next ID the way `intern` does, then publish it late.
    let id = interner.next_id.fetch_add(1, Ordering::Relaxed);
    let writer = {
        let interner = Arc::clone(&interner);
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            interner
                .id_to_string
                .insert(InternedString::from_raw(id), Arc::from("late"));
        })
    };
    let all = interner.get_all_strings();
    writer.join().expect("writer thread");
    assert_eq!(all.len(), base + 1);
    assert_eq!(all.last().map(String::as_str), Some("late"));
}

/// A scan stops its watermark at an id that a concurrent capacity rollback
/// gave back, so the string that later takes that id is still scanned.
#[test]
fn for_each_string_from_stops_at_a_rolled_back_id() {
    let interner = Arc::new(StringInterner::new());
    interner.intern("kept").expect("intern");
    // Two interns reserved ids 1 and 2 and have not stored their strings.
    interner.next_id.store(3, Ordering::Relaxed);
    let roller = {
        let interner = Arc::clone(&interner);
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            // Both went over the cap and gave their ids back.
            interner.next_id.store(1, Ordering::Relaxed);
        })
    };
    let mut seen = Vec::new();
    let watermark = interner.for_each_string_from(0, |s| seen.push(s.to_string()));
    roller.join().expect("roller");
    assert_eq!(seen, ["kept"]);
    assert_eq!(watermark, 1);

    let reused = interner.intern("reused").expect("intern");
    assert_eq!(reused.as_u32(), 1);
    let mut later = Vec::new();
    let watermark = interner.for_each_string_from(watermark, |s| later.push(s.to_string()));
    assert_eq!(later, ["reused"]);
    assert_eq!(watermark, 2);
}

/// A clear gives the interner a new generation; nothing else does.
#[test]
fn generation_changes_only_on_clear() {
    let interner = StringInterner::new();
    let other = StringInterner::new();
    let first = interner.generation();
    assert_ne!(first, other.generation());
    interner.intern("x").expect("intern");
    assert_eq!(interner.generation(), first);
    interner.clear();
    assert_ne!(interner.generation(), first);
}
