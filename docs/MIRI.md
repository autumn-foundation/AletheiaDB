# Miri - Undefined Behavior Detection for AletheiaDB

## Overview

[Miri](https://github.com/rust-lang/miri) is an interpreter for Rust's mid-level intermediate representation (MIR). It can detect certain classes of undefined behavior (UB) in unsafe Rust code, including:

- Out-of-bounds memory accesses
- Use-after-free
- Invalid pointer arithmetic
- Data races in concurrent code
- Violations of Rust's aliasing rules (Stacked Borrows / Tree Borrows)
- Uninitialized memory reads

**Status**: Miri runs every night on each module with `unsafe` code that it can interpret. See [What Miri Validates](#what-miri-validates-in-aletheiadb).

## Quick Start

### Installation

```bash
# Install miri component (requires nightly Rust)
just miri-setup

# Or manually:
rustup +nightly component add miri
cargo +nightly miri setup
```

### Running Miri

```bash
# Run the CI lane: every module with unsafe code that Miri can run
just miri

# Run the library tests that match a filter
just miri-test storage::wal::ring_buffer::

# The same, with test output
just miri-verbose storage::wal::ring_buffer::
```

## Configuration

Miri reads its flags only from the `MIRIFLAGS` environment variable. The CI lane
sets `MIRI_FLAGS` from `crates/xtask/src/lanes.rs`, and the `just` recipes set
the same value.

| Flag | Purpose |
|------|---------|
| `-Zmiri-strict-provenance` | Rejects pointer-integer casts that lose provenance |

Do not add `-Zmiri-disable-isolation` to the lane. With isolation, Miri uses a
virtual clock, so tests with timeouts do not depend on the speed of the machine.
A test that uses files needs it: pass it by hand.

## Known Limitations

### 1. Foreign Function Interface (FFI)

**Issue**: Miri cannot execute external C/C++ code. usearch (the vector index)
and simsimd (the vector distance functions) are such code.

### 2. One unsupported operation stops the run

**Issue**: Miri stops the whole test process at the first operation it does not
support: an FFI call, a file mapping, or a file access with isolation on. The
tests after it do not run.

**Solution**: Give Miri a filter that names only tests it can run. If one test of
a module needs an unsupported operation, skip that test:

```rust
#[test]
#[cfg_attr(miri, ignore = "usearch FFI not supported by Miri")]
fn test_usearch_integration() {
    // Test that calls usearch
}
```

### 3. Async Runtime Limitations

**Issue**: Miri has limited support for advanced tokio features.

**Solution**: Basic async/await works, but complex runtime interactions may fail.

```rust
#[tokio::test]
#[cfg_attr(miri, ignore = "complex tokio features")]
async fn test_complex_async() {
    // Test with tokio::spawn, channels, etc.
}
```

### 4. Performance

**Issue**: Miri is ~1000x slower than native execution.

**Solution**:
- Run selectively: `just miri-test specific_test`
- Focus on unsafe code modules

## What Miri Validates in AletheiaDB

The lists are `MIRI_MODULES` in `crates/xtask/src/lanes.rs` and
`MIRI_CANNOT_RUN` in `crates/xtask/src/lanes/tests.rs`. A test in xtask fails when a source file with
`unsafe` code is in neither list.

### Validated every night

| Module | Unsafe operations |
|--------|-------------------|
| `src/storage/wal/ring_buffer.rs` | Lock-free slots shared between threads |
| `src/core/vector/serialization.rs` | Views of vectors as bytes |

### Not validated: Miri cannot run it

| Module | Reason |
|--------|--------|
| `src/daemon_lock.rs` | Calls `libc::kill` |
| `src/index/vector/hnsw.rs` | Calls usearch, a C++ library |
| `src/storage/index_persistence/graph.rs` | Maps a file into memory |
| `src/storage/wal/segment_reader.rs` | Maps a file into memory |
| `src/storage/wal/flush_coordinator.rs` | Test-only code that turns a socket into a file |

## Interpreting Miri Errors

### Common Error Patterns

#### 1. Use-After-Free

```
error: Undefined Behavior: pointer to alloc12345 was dereferenced after this allocation got freed
```

**Cause**: Accessing memory after it's been deallocated.

**Fix**: Check lifetimes, ensure no dangling pointers.

#### 2. Data Race

```
error: Undefined Behavior: Data race detected between Write of size 8 at 0x10003e5b0 and Read of size 8
```

**Cause**: Concurrent access without proper synchronization.

**Fix**: Add atomic operations, mutexes, or memory barriers.

#### 3. Strict Provenance Violation

```
error: Undefined Behavior: out-of-bounds pointer arithmetic
```

**Cause**: Invalid pointer-integer cast or arithmetic.

**Fix**: Use `.cast()`, `.addr()`, `.with_addr()` for provenance-preserving operations.

#### 4. Aliasing Violation (Stacked Borrows)

```
error: Undefined Behavior: attempting a read access using <tag> at alloc12345, but that tag does not exist in the borrow stack
```

**Cause**: Conflicting mutable/immutable borrows in unsafe code.

**Fix**: Review pointer aliasing, ensure no overlapping mutable access.

## Development Workflow

### Pre-Commit Checks

Miri is **not** part of pre-commit hooks (too slow). Run manually for unsafe code changes:

```bash
# After modifying unsafe code
just miri-test module_name

# After adding unsafe code to a new file, list the file in MIRI_MODULES
# (crates/xtask/src/lanes.rs) or MIRI_CANNOT_RUN (lanes/tests.rs)
cargo test -p xtask

# Or for specific unsafe function
just miri-test test_unsafe_function
```

### CI Integration

Miri runs nightly in `.github/workflows/nightly.yml`:

- **Frequency**: Daily at 00:00 UTC + on-demand
- **Command**: `cargo xtask ci miri`
- **Mode**: Strict. Undefined behavior or a failed test turns the job red. The
  workflow does not run on pull requests.

### When to Run Miri

**Always run Miri when**:
- Writing or modifying `unsafe` blocks
- Implementing lock-free data structures
- Using raw pointers or transmute
- Working with memory-mapped I/O
- Implementing SIMD (test scalar fallback)

**Not needed for**:
- Pure safe Rust code
- Simple property changes
- Documentation updates
- Test additions (unless testing unsafe code)

## Advanced Usage

### Tree Borrows (Experimental)

Alternative aliasing model to Stacked Borrows:

```bash
just miri-tree-borrows storage::wal::ring_buffer::
```

**Pros**: More permissive, fewer false positives
**Cons**: Experimental, may miss some UB

### Custom Flags

Set `MIRIFLAGS` yourself:

```bash
# Increase preemption rate for more thorough race detection
MIRIFLAGS="-Zmiri-preemption-rate=0.1" cargo +nightly miri test

# Disable strict provenance for legacy code
MIRIFLAGS="-Zmiri-permissive-provenance" cargo +nightly miri test

# Combine multiple flags
MIRIFLAGS="-Zmiri-tree-borrows -Zmiri-backtrace=full" cargo +nightly miri test
```

### Debugging with Miri

```bash
# Run single test with full output
RUST_BACKTRACE=full cargo +nightly miri test test_name -- --nocapture

# Show intermediate MIR
cargo +nightly miri run --emit=mir

# Check specific file
cargo +nightly miri run --bin binary_name
```

## Best Practices

### 1. Annotate Safety Invariants

```rust
// SAFETY: Pointer is valid for the lifetime of the allocation.
// The slice length matches the allocation size (checked above).
unsafe {
    std::slice::from_raw_parts(ptr, len)
}
```

### 2. Provide Scalar Fallbacks

```rust
#[cfg(not(miri))]
pub fn fast_simd_operation() { /* ... */ }

#[cfg(miri)]
pub fn fast_simd_operation() {
    scalar_fallback()
}
```

### 3. Use `cfg_attr` for Test Isolation

```rust
#[test]
#[cfg_attr(miri, ignore = "reason")]
fn test_ffi_heavy() { /* ... */ }
```

### 4. Test Concurrency Thoroughly

```rust
#[test]
fn test_concurrent_access() {
    // Spawn multiple threads
    let handles: Vec<_> = (0..10)
        .map(|_| std::thread::spawn(|| {
            // Concurrent operations
        }))
        .collect();

    for handle in handles {
        handle.join().unwrap();
    }
}
```

## Troubleshooting

### Problem: "miri: command not found"

**Solution**:
```bash
rustup +nightly component add miri
cargo +nightly miri setup
```

### Problem: "unsupported operation: can't call foreign function"

**Solution**: Mark test with `#[cfg_attr(miri, ignore)]` or provide pure-Rust alternative.

### Problem: Tests timeout under Miri

**Solution**: Reduce test dataset size or use `--test-threads=1` to avoid thread explosion.

### Problem: False positive in library code

**Solution**: Check Miri version, consider `-Zmiri-permissive-provenance`, report upstream.

## References

- [Miri GitHub Repository](https://github.com/rust-lang/miri)
- [Strict Provenance Experiment](https://rust-lang.github.io/rfcs/3559-rust-has-provenance.html)
- [Stacked Borrows Explained](https://github.com/rust-lang/unsafe-code-guidelines/blob/master/wip/stacked-borrows.md)
- [Tree Borrows (experimental)](https://perso.crans.org/vanille/treebor/)

## Future Work

- [ ] Add Miri to pre-merge checks for unsafe code PRs
- [ ] Create Miri-specific test suite for concurrency edge cases
- [ ] Investigate Tree Borrows for production use
- [ ] Add custom shims for usearch if possible
