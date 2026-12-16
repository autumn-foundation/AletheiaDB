# Plan: start reconstruction from a cached ancestor (Issue #3960)

## Problem

On a cache miss, `reconstruct_node_properties_iterative` and
`reconstruct_edge_properties_iterative` walk back to the anchor. They do not
look in the caches for the versions on the walk. In a history scan, the
previous version is usually in the cache. The walk still reads up to
`anchor_interval - 1` versions and applies each delta.

## Brainstorming

1. Look in the primary cache at each step of the walk (not the target: the
   caller looked already). Stop at the first hit. Use it as the start value.
   Rejected after measurement: a lookup costs about as much as one hot step
   (+22% on a cold chain of 10).
2. Also look in the anchor cache at each step (the issue). Rejected: the
   anchor cache holds only anchors, so the lookup misses at each delta step.
3. Look in the anchor cache only when the hot read misses, before the cold
   read. A hit removes one cold read. The hot path does not pay for it.
4. Keep a per-entity "last reconstructed" slot. Rejected: new state that
   needs invalidation and memory limits.
5. Cache only every k-th reconstruction. Rejected: the write path already
   caches each version, so the cache is usually warm.
6. Look in the primary cache for the predecessor only. A scan in version
   order read the predecessor just before, so it is in the cache.

Selected: options 6 and 3. For an ancestor not in the hot tier, look in
the primary cache too, before the anchor cache.

## Reverse brainstorming (how to make it worse)

| Bad idea | Result | Counter-measure |
|----------|--------|-----------------|
| Look in the cache for the target again | Double lookup on each miss | Skip the target step |
| Look in the cache before the depth check | The walk can go past the limit | Depth check first |
| Use a cached base, then apply the anchor too | Wrong properties | After a hit, the list holds only deltas |
| Count a partial hit as a cache hit | `hit_rate` goes up, but work was done | New counter, a subset of `full_reconstructions` |
| Make a deep copy of the cached map | Allocation on each miss | `Arc`-backed clone; copy on first edit |
| Change the error when nothing is cached | Callers see new errors | Same walk and errors when no ancestor is cached |

## Six thinking hats

- **White (facts):** the default `anchor_interval` is 10. The write path puts
  each new version in the primary cache. Properties do not change for a
  `VersionId`. No code invalidates cache entries. TinyLFU only evicts
  them, and test helpers clear them.
- **Red (feeling):** the anchor cache comment says anchors are "base points
  for delta reconstruction", but the walk never uses it. Fix that gap.
- **Black (risks):** (a) a cold chain pays one more cache lookup (option 6).
  (b) If an ancestor older than the cached base is gone, the read now succeeds,
  where before it gave `MissingAnchor`. This is the same contract as a cached
  target, and the cached value is correct. (c) `CacheMetrics` gets a new
  public field, which breaks struct literals outside the crate.
- **Yellow (benefits):** a scan in version order applies one delta for each
  miss, not about `anchor_interval / 2`. A cold anchor that is in the anchor
  cache needs no cold read.
- **Green (alternatives):** option 4 if the cache is often cold.
- **Blue (process):** plan -> baseline benchmark -> RED tests -> GREEN ->
  REFACTOR -> benchmark again -> docs -> agent review -> PR.

## Spec (invariants)

- S1: For each cache state, the result is equal to a walk to the anchor.
- S2: When no ancestor is cached, the errors do not change
  (`VersionNotFound`, `MissingAnchor`, `MaxDepthExceeded`,
  `CorruptedVersionChain`).
- S3: The walk takes no more steps than `max_reconstruction_depth`.
  The depth check comes before the cache lookup.
- S4: `partial_cache_hits` increases by one for each miss that starts from a
  cached ancestor. It is never more than `full_reconstructions`.

Verus is not available in this environment and the repository has no Verus
specs. A property test checks S1 and S4 for random chains and random cache
states. Unit tests check S2 and S3.

## Tests (RED)

- Node and edge: after the cache is cleared, a read of `v(k)` and then
  `v(k+1)` increases `partial_cache_hits` by one.
- Node: a cached ancestor gives the correct result when the anchor is gone.
  With no cached ancestor, the result is `MissingAnchor` (S2).
- Node: the depth limit applies before the cache lookup (S3).
- Node: a hot ancestor past the predecessor is not looked up. An ancestor
  that is not in the hot tier is looked up.
- Node and edge: the anchor cache replaces an anchor that is not in the hot
  tier. A hot anchor does not count as a partial hit.
- Property test (S1, S4): random chains, random warm subsets.

## Review changes

Four agent reviews (correctness, performance, tests, docs) gave these
changes:

- The walk uses `peek`, not `get`. `get` marks an entry as hot, so a long
  scan can push out the hot entries.
- The walk does not look up a predecessor that is a hot anchor. The next
  step reads its record at the same cost.
- The cold read goes to the tiered layer. Before, it looked in the hot map
  again.
- The start value comes out of the loop. The walk keeps only deltas, so the
  three "corrupted chain" branches that could not run are gone.
- `cache_metrics()` clamps `partial_cache_hits` to `full_reconstructions`.
  A concurrent miss can add to both counters between the two loads.
- New tests: a hot anchor predecessor, a key removal after a cached base,
  and the `MaxDepthExceeded` entity. The property test also removes hot
  versions, turns off the primary cache, and checks the counters per read.
- Tiered-storage tests: an edge chain with cold versions, a cold anchor from
  the anchor cache (one cold read, not two), and a failed cold read.
- Not done: a benchmark for a cold-tier chain.

## Benchmark

`reconstruction_scan` in `benches/historical_storage.rs`: one node with 100
versions, `anchor_interval` 10. Each iteration clears the caches, then reads
each version, in order (`sequential`) or in a fixed random order (`random`).

## Results

`cargo bench --bench historical_storage`, 4 vCPU cloud container, median of
criterion's estimate. Each scan is 100 reads.

| Benchmark | Before | After | Change |
|-----------|-------:|------:|-------:|
| `reconstruction_scan/sequential` | 65.7 µs | 57.3 µs | -12.8% |
| `reconstruction_scan/random` | 71.3 µs | 65.4 µs | -8.3% |
| `cache_miss_reconstruction/props/10` | 884 ns | 936 ns | +5.9% |
| `cache_miss_reconstruction/props/100` | 2.12 µs | 2.04 µs | -3.8% |

"After" is the code after the review changes. Between runs, the
`cache_miss_reconstruction` results change by about 5%.

The gain is smaller than the 3-5x in the issue. A hot step (map read and a
one-key delta) costs about 20 ns, near the cost of one cache lookup. Most of
the time for each read is fixed: the map copy on the first edit and the cache
insert. The gain is larger when each step is a cold read, which this
benchmark does not measure. `cache_miss_reconstruction` has a primary cache
of capacity 0, so the one lookup always misses. That is the worst case.

## Addendum: structural carry-forwards (2026-12-15)

Every ordinary update appends a structural carry-forward before the new
write (ADR-0061), so a real chain alternates write, carry-forward, write.
`get_node_history` and other history scans skip carry-forwards, so the
version a scan read just before is two steps back, not one. The lookup at
the predecessor always missed, and each history read walked to the anchor.
The benchmark above calls `add_node_version` directly and has no
carry-forwards, so it did not show this.

Change: the walk also looks up each hot delta while every version it passed
after the target is structural. The window ends at the first non-structural
delta, so a chain without carry-forwards does exactly the lookups it did
before. S1 to S4 are unchanged. The property test now marks random versions
structural.

`examples/bolt_temporal_reconstruction_workload.rs` (500 nodes, 50 writes
each, `anchor_interval` 50), callgrind: query phase 755.4M to 189.1M
instructions (-75.0%), whole run 2,003.3M to 1,437.0M (-28.3%).

