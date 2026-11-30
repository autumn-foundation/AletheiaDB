# ADR-0068: Buffer-Reuse Adjacency Reads

**Status:** Accepted
**Date:** 2026-11-29
**Deciders:** AletheiaDB Core Team
**Categories:** index, performance, api
**Issue:** #3808
**Related:** [ADR-0060](0060-background-adjacency-maintenance.md) (Issue #3810),
Issue #3788 (replica apply gate)

## Context

Issue #3808 found that `get_outgoing_edges` / `get_incoming_edges` make one
heap allocation on each call. The issue gave the cause as "no default
compaction". ADR-0060 (#3810) added the default compaction worker, so reads
now reach the frozen-CSR fast path.

That did not remove the allocation. Both paths return a new `Vec<EdgeId>`.
The fast path collects into a `Vec`. The merged path also fills a `Vec`.
Compaction only moved the allocation from one line to the other.

Baseline, `examples/bolt_workload.rs` (5,000 nodes, degree 8, 4,000 read
iterations, dhat):

| Read path | Calls | Allocations |
|---|---|---|
| Frozen (fast) | 265,226 | 265,226 |
| Merged (delta) | 26,774 | 26,774 |
| **Total** | **292,000** | **292,000 (16.1% of all allocations)** |

The `_iter` variants do not allocate, but they have two hazards:

- They keep a shard guard until they drop. A same-thread
  `compact_adjacency()` deadlocks (ADR-0060).
- They are not in the replica apply gate (#3788). On a replica they can see a
  part-applied batch.

## Decision

Add four reads that append to a buffer that the caller supplies, on
`CurrentStorage` and on `AletheiaDB`:

- `get_outgoing_edges_into(node, &mut Vec<EdgeId>) -> usize`
- `get_incoming_edges_into(node, &mut Vec<EdgeId>) -> usize`
- `get_outgoing_edges_with_label_into(node, label, &mut Vec<EdgeId>) -> usize`
- `get_incoming_edges_with_label_into(node, label, &mut Vec<EdgeId>) -> usize`

Rules:

1. **Append, do not clear.** Existing entries stay. The return value is the
   number appended. One buffer can hold the outgoing and the incoming edges.
2. **Same result as the `Vec` read.** Same edges, same order. On the merged
   path, `_into` uses `MergedAdjacencyGuard::append_edge_ids`, which reads
   through the de-duplicating `iter()`. The `Vec` reads keep their trunk code.
   `Vec::new()` plus `_into` made about 70 more instructions per call
   (amortized `reserve`). A model-based proptest compares the two forms on the frozen
   path and on the merged path.
3. **No guard after return.** The shard guard drops before the call returns.
4. **Gated on a replica.** The read runs in the apply gate through the new
   `ApplyGate::read_append`.
5. **Retry-safe.** The gate can run a read again when a publish races it.
   `read_append` truncates the buffer to its entry length before each attempt.
   The buffer then keeps only the appends of one attempt. Without this, a
   retry adds the edges two times.
6. **No new atomics.** The hot path gets no atomic RMW (#3811).

Internal callers that read both directions now use one buffer:
`AletheiaDB::count_connected_edges` and the commit-time delete write-skew check.

Rejected:

- Change the return type (`SmallVec`, `Arc<[EdgeId]>`). This breaks the public
  API.
- A callback (`for_each_outgoing_edge`). The callback runs under the gate and
  the shard guard. A callback that writes or compacts can deadlock.
- A per-node cached `Arc<[EdgeId]>`. This costs memory and invalidation work
  on each write.

## Consequences

### Positive

- A loop that reuses one buffer makes no allocation per hop.
- The `Vec` reads keep one allocation per call and their instruction cost.
  Tests make sure of the allocation count.

`bolt_workload` (5,000 nodes, degree 8, 4,000 iterations). The trunk binary
against one binary with `BOLT_REUSE_BUFFER=0` (`Vec` reads) and `=1` (`_into`
reads). Allocations from dhat. Instructions from callgrind with
`--fair-sched=yes`, inclusive cost of `main`. The background worker adds noise
to the whole-process total, so the table does not use it.

| Metric | Trunk | `Vec` reads | `_into` reads | Δ (`_into` vs trunk) |
|---|---|---|---|---|
| Allocations, adjacency reads | 292,000 | 292,000 | 3 | **-100%** |
| Allocations, whole run | 1,812,211 | 1,811,642 | 1,519,649 | **-16.1%** |
| Bytes allocated, whole run | 333.7 MB | 324.5 MB | 306.4 MB | -8.2% |
| Instructions, `main` | 1,382.8M | 1,382.7M | 1,350.2M | **-2.4%** |
| Instructions, `malloc` + `free` | 365.2M | 365.4M | 327.6M | -10.3% |
| Instructions, gated adjacency read | 118.5M | 117.6M | 109.8M | -7.3% |

### Negative

- Eight more public methods: four on `CurrentStorage`, four on `AletheiaDB`.
  The two guard helpers are `pub(crate)`.
- A caller that forgets `clear()` gets old entries plus new entries. The docs
  and the method names (`_into`, append) state this.
- The no-allocation rule needs spare capacity for the node degree, not for the
  result. The degree counts deleted edges that are not yet compacted.
- The `_with_label` reads reserve the unfiltered degree. This is the same as
  the `Vec` reads.
- Not in scope: `_into` forms for `ReadTransaction` and `GraphView` (trait
  changes), and `Snapshot` (historical path).
