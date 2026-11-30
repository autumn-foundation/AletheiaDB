{
  "lastUpdate": 1796005152266,
  "repoUrl": "https://github.com/autumn-foundation/AletheiaDB",
  "entries": {
    "AletheiaDB Benchmarks": [
      {
        "commit": {
          "author": {
            "email": "markmasterson@gmail.com",
            "name": "Mark Masterson",
            "username": "madmax983"
          },
          "committer": {
            "email": "noreply@github.com",
            "name": "GitHub",
            "username": "web-flow"
          },
          "distinct": true,
          "id": "5b58c8e467686ca9ac55379307fa3fa8ffa9bccb",
          "message": "⚡ Allocation-free property-index reads: HashSet buckets (allocs -8.4%) (#3907)\n\nFixes #3821.\n\n## Scope after merging trunk\n\n#3913 (Issue #3830) landed on trunk while this PR was open. It fixes the\n**write** path with a copy-on-write `ArcSwap` registry. This PR now\nkeeps trunk's registry and adds only the **read** path that #3821\nflagged.\n\n## Problem\n\nEach value bucket in `prop_index` was a `DashSet<NodeId>`.\n`find_nodes_by_property_indexed` iterated the bucket, and\n`DashSet::iter()` allocates one guard for each shard (16 on a 4-core\nmachine). So each indexed lookup paid 16 allocations, even for a small\nbucket.\n\n## Change\n\n- Each bucket is a plain `HashSet<NodeId, IdHashBuilder>` under the\nouter `DashMap` shard lock. The issue proposed a `RwLock`, but the outer\nlock already guards the bucket, so no new lock is needed. A read\nallocates only its result `Vec`, at its exact size.\n- A remove uses `remove_if_mut`: the remove and the empty-bucket reclaim\nrun under one guard. `entry()` is not used, because it reserves a slot\nand can rehash a full shard on a delete.\n- The duplicate `is_empty()` guard in `try_index_vector` is removed.\n- No public API change.\n\nLock order: unchanged. The inner `DashSet` locks are gone, and the outer\nshard lock is a leaf, as before. A remove now takes the outer shard\nwrite lock, so removes from buckets in one shard occur one at a time.\nInserts already took that lock through `entry()`.\n\n## Measurement (`examples/bolt_workload.rs`, trunk `0a2fd60` vs this\nbranch, same machine)\n\n| Metric | Trunk | Branch | Δ |\n|---|---|---|---|\n| dhat blocks (400/1600/400) | 77,590 | 71,063 | **−6,527 (−8.4%)** |\n| dhat bytes | 13,592,645 | 13,422,437 | −1.3% |\n| callgrind Ir (800/3200/800, maintenance off) | 136,174,194 |\n132,420,871 | −2.8% |\n\n## TDD\n\n- **RED:** `tests/property_index_alloc.rs` uses a counting allocator. On\n`DashSet` buckets, an indexed lookup made 17 allocations (16 shards +\nresult).\n- **GREEN:** an `Int` or `String` lookup makes 1 allocation, and a miss\nmakes 0. Same-value updates and deletes on an indexed label cost the\nsame as on a store with no index.\n- **REFACTOR:** `tests/property_index_model.rs` is a proptest model\ncheck: multi-key labels, label change through `replace_node`, PATCH\nupdates, deletes, enable/drop, and `Int`/`String`/`Bool`/`Float` values.\nTrunk's `property_index_registry_alloc` (3) and\n`property_secondary_index` (17) pass unchanged.\n\n## Review\n\nThree review agents checked concurrency, performance/API, and tests/docs\nbefore the merge. Their findings are applied: `remove_if_mut` in place\nof `entry()`, serialized allocation tests, more model coverage, and STE\ndoc wording. The concurrency review noted an older race: a lookup that\nruns during a concurrent `drop_property_index` can see a partial bucket.\nThis PR does not change it.\n\n## Checks\n\n- `cargo fmt --all`: clean.\n- `cargo clippy --all-targets -D warnings` with the CI features plus\n`cypher`: clean.\n- Property-index integration tests (26) and lib tests (6): pass after\nthe merge.\n\n🤖 Generated with [Claude Code](https://claude.com/claude-code)\n\nhttps://claude.ai/code/session_01MxDNjmD8PKuqpUUmTQXMxC\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-11-29T20:05:15-06:00",
          "tree_id": "f777528628d0d57fe33f4d1e8445b41bc53daeea",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/5b58c8e467686ca9ac55379307fa3fa8ffa9bccb"
        },
        "date": 1796005152265,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 155.2097271646485,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 16.969288986395824,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 210.48876028425494,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 175.52088594741818,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 240.10867707638462,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 343342.85429811553,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}