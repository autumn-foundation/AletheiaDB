use super::*;

#[test]
#[should_panic(expected = "LSN Allocator Overflow")]
fn test_allocator_overflow_boundary() {
    // Start just before the limit
    let alloc = LsnAllocator::starting_at(LSN(u64::MAX - 1));

    // This should succeed and return MAX-1
    let lsn = alloc.allocate();
    assert_eq!(lsn, LSN(u64::MAX - 1));

    // This should panic because next_lsn is now MAX (reserved/invalid)
    let _ = alloc.allocate();
}

#[test]
#[should_panic(expected = "LSN Allocator Overflow")]
fn test_batch_allocation_boundary() {
    // Start 10 steps before limit
    let alloc = LsnAllocator::starting_at(LSN(u64::MAX - 10));

    // Allocate exactly 10 items [MAX-10, ..., MAX-1]
    let (start, end) = alloc.allocate_batch(10);
    assert_eq!(start, LSN(u64::MAX - 10));
    assert_eq!(end, LSN(u64::MAX - 1));

    // Next allocation should fail as next_lsn is now MAX
    let _ = alloc.allocate();
}

#[test]
fn test_batch_allocation_exact_fit_succeeds() {
    // Start 10 steps before limit
    let alloc = LsnAllocator::starting_at(LSN(u64::MAX - 10));

    // Allocate exactly 10 items [MAX-10, ..., MAX-1]
    // This MUST succeed (not panic) for the code to be correct.
    // A mutant changing `>` to `>=` in the check would panic here.
    let (start, end) = alloc.allocate_batch(10);
    assert_eq!(start, LSN(u64::MAX - 10));
    assert_eq!(end, LSN(u64::MAX - 1));
}
