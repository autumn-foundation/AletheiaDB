# Plan: allocation-free property-index registry (Issue #3830)

## Problem

`CurrentIndexes::insert_node` and `remove_node` walk `prop_index_enabled`, a
`DashMap<(label, key), ()>`, on each call when one or more property indexes
are enabled. `dashmap::Iter` allocates one `Arc` for each shard it enters,
also when a shard is empty. With 16 shards, each create costs 16 allocations
(80,000 blocks for 5,000 creates). The walk also visits all enabled pairs,
not only the pairs for the label of the node.

`is_empty()` has a cost: it takes a read lock on each shard.

The issue tried `with_shard_amount(2)`. It removed 70,000 of 80,000 blocks,
but it kept 2 allocations for each call and the scan of all pairs.

## Brainstorming

1. Pin the shard count to 2 (the issue). Rejected: measured as too small.
2. Copy-on-write snapshot in an `ArcSwap`, grouped by label. A read is one
   atomic load with no allocation. A write (enable, disable) is rare and
   already serialized.
3. `RwLock<HashMap<..>>`. Rejected: concurrent creates contend on the
   reader count.
4. `DashMap<label, keys>` with `get`. No allocation, but one shard lock for
   each call.
5. `AtomicBool` fast path in front of the old map. Does not help when an
   index is enabled.

Selected: option 2. `arc-swap` is already a dependency.

## Reverse brainstorming (how to make it worse)

| Bad idea | Result | Counter-measure |
|----------|--------|-----------------|
| Publish the snapshot before the backfill | A reader sees a half-full index as enabled | Publish last, as before |
| Plain `store` from two writers | One enable is lost | `rcu` (retry on conflict) |
| Look up only the new label | A label change keeps a stale bucket | Look up old and new labels |
| Look up the label twice on a same-label update | Double work | One lookup when the labels are equal |
| `load_full` on the hot path | Shared refcount contention | `load` (debt slot, no refcount write) |
| Hold the guard for a long time | Debt slots run out | Guard lives only for one `insert_node` or `remove_node` call |

## Six thinking hats

- **White (facts):** 80,000 blocks = 5,000 creates x 16 shards.
  `DashMap::is_empty` locks each shard. Enable and disable run under
  `snapshot_lock.write()`.
- **Red (feeling):** a global scan on each create is the wrong design. Change
  the design, not the shard count.
- **Black (risks):** release order of the publish, label-change logic, and
  the order of `property_index_pairs` (now sorted, before unspecified; no
  caller depends on the order).
- **Yellow (benefits):** zero registry allocations for each create, update,
  and delete. Work is O(keys of the label), not O(all pairs). The no-index path
  is one atomic load, not 16 lock operations.
- **Green (alternatives):** option 4 if `arc-swap` must go.
- **Blue (process):** RED allocation test -> GREEN registry -> REFACTOR ->
  dhat and callgrind measurement -> docs -> agent review -> PR.

## Spec (invariants)

- R1: A pair is in the registry if and only if it is enabled.
- R2: The keys for a label have no duplicates. No label has an empty key
  list.
- R3: A reader that sees a pair has also seen the full backfill for it.
- R4: `insert_node` and `remove_node` do not allocate for the registry.

Verus is not available in this environment and the repository has no Verus
specs. A property test checks R1, R2, and the index against a scan. An
allocation test checks R4. R3 keeps the existing publish-last order.

## Tests (RED)

- `tests/property_index_registry_alloc.rs`: an in-place update and a delete
  with an enabled index allocate no more than with no index.
- Unit property test: random enable, disable, create, update, relabel, and
  remove; the index must equal a scan and the registry must hold R1 and R2.

## Review changes

- `ValueKey::Str` holds an `Arc<str>`, not a `Box<str>`. `value_key` does not
  allocate now, so a remove adds zero allocations.
- `is_indexable` uses an exhaustive match.
- New tests: a create with indexes on other labels, parallel enables, and an
  empty-registry check (R2).
- Not done: an `AtomicBool` in front of the `ArcSwap` load (saves about 5 to
  15 ns, adds a second sync primitive). Not done: the per-write
  `Namespace(String)` allocation in `intern_namespace` (separate issue).

## Results

`examples/bolt_workload.rs`, 5,000 nodes, 40,000 edges, 4,000 read
iterations, `ALETHEIADB_ADJACENCY_MAINTENANCE=off`, valgrind 3.22. The
callgrind count is for the main thread only (`--separate-threads=yes`),
because the count for background threads changes with machine load.

| Counter | Before | After | Delta |
|---------|-------:|------:|------:|
| dhat blocks | 1,779,682 | 1,686,684 | -92,998 (-5.23%) |
| dhat bytes | 274,303,334 | 272,331,862 | -1,971,472 (-0.72%) |
| callgrind Ir, main thread | 1,410,248,526 | 1,389,912,591 | -20,335,935 (-1.44%) |

The registry change removes 80,000 blocks (5,000 creates x 16 shards). The
`Arc<str>` value key removes the other 13,000. `sink=4092000` is the same
before and after.
