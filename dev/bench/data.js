{
  "lastUpdate": 1796055748042,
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
          "id": "04014a2d9fa903af7e4e4ed18bc2d77c669f7784",
          "message": "perf(adjacency): buffer-reuse `_into` adjacency reads (#3808) (#3909)\n\nCloses #3808.\n\n## Problem\n\n#3810 (ADR-0060) added default background compaction, so adjacency reads\nreach the frozen-CSR fast path. The allocation stayed.\n`get_outgoing_edges` / `get_incoming_edges` return a new `Vec` on each\ncall, on the frozen path and on the merged path. Compaction only moved\nthe allocation from one line to the other.\n\nBaseline on trunk (`examples/bolt_workload.rs`, dhat): **292,000 of\n292,000** adjacency calls allocate (265,226 frozen, 26,774 merged),\n**16.1%** of all allocations.\n\n## Change\n\n- New reads on `AletheiaDB` and `CurrentStorage`:\n`get_{outgoing,incoming}_edges_into` and\n`get_{outgoing,incoming}_edges_with_label_into`. Each appends to a\ncaller buffer and returns the count appended. With a warm buffer the\ncall does not allocate.\n- Unlike `_iter`, the call keeps no shard guard after it returns, and it\nruns in the replica apply gate (#3788).\n- **Retry safety.** The gate re-runs a read when a publish races it. A\nnaive append would add the edges two times. New `ApplyGate::read_append`\ntruncates the buffer to its entry length before each attempt, on the\nspin path and on the blocking fallback.\n- `count_connected_edges` and the commit-time delete write-skew check\nnow use one buffer for both directions.\n- The `Vec` reads keep their trunk code. Routing them through `_into`\ncost about 70 more instructions per call (amortized `reserve`), so I\nreverted that.\n- `BOLT_REUSE_BUFFER=1` switch in `bolt_workload` to measure the `_into`\nform.\n- ADR-0068, CLAUDE.md note, CHANGELOG entry.\n\n## Results (`bolt_workload`, 5,000 nodes, degree 8, 4,000 iterations)\n\n| Metric | Trunk | `Vec` reads | `_into` reads | Δ (`_into` vs trunk) |\n|---|---|---|---|---|\n| Adjacency allocations | 292,000 | 292,000 | 3 | **-100%** |\n| Allocations, whole run | 1,812,211 | 1,811,642 | 1,519,649 |\n**-16.1%** |\n| Instructions, `main` (callgrind `--fair-sched=yes`) | 1,382.8M |\n1,382.7M | 1,350.2M | **-2.4%** |\n| Instructions, `malloc` + `free` | 365.2M | 365.4M | 327.6M | -10.3% |\n\n## CI fixes in this PR\n\n**1. Temporal vector snapshot retries (commits 2 and 4).**\n`index::vector::temporal::tests::test_concurrent_snapshot_creation`\nfailed on CI with \"Exceeded maximum snapshot creation retries\". Snapshot\ncreation builds outside the locks, then re-validates. It gave up after 3\nlost races, so `on_transaction_at` returned an error under contention.\n\n- **Fix:** when the retries are spent, it builds one full snapshot under\nthe `current_state` write lock. A full snapshot needs no base, so it\ncannot go stale. The lock order does not change.\n- **RED:** `spent_retries_fall_back_to_a_locked_full_snapshot` failed\nwith the CI error.\n- **GREEN:** the concurrent test passed 300 of 300 runs, with 4\nprocesses in parallel.\n- **Coverage:** two more tests cover the fallback's `max_snapshots` trim\nand its missing-HNSW-config error. `codecov/patch` now reports all\nchanged lines covered.\n\n**2. Property-index race test on Windows (commit 3).**\n`enable_races_concurrent_writers_equals_scan` started 4 busy-loop\nthreads, whatever the core count. On the 4-vCPU Windows runner they took\nevery core, and a seed write failed with \"Group commit timeout waiting\nfor epoch 135\": the WAL flusher missed its 10 s deadlock bound. The test\nnow leaves 2 cores free (`available_parallelism - 2`, clamped to 1..=4).\nIt still adds load, and it skips nothing.\n\n## Process\n\nRed → green → refactor. I did the planning with brainstorming, reverse\nbrainstorming and six hats. The reverse brainstorm found the gate-retry\nduplicate hazard before any code was written.\n\n- **Red:** the new tests did not compile against trunk. I also removed\nthe truncate and confirmed that the retry test fails (`left: 6, right:\n3`).\n- **Green / refactor:**\n  - CI-feature lib suite: 6,061 passed.\n  - Full CI-feature `cargo test --no-fail-fast`: 8,410 passed.\n- 2 tests failed locally only. They inject errors by making a directory\nread-only with `chmod`. This container runs as root, and root ignores\nthat, so the tests fail here. They pass on CI.\n- **Review:** three review agents ran (concurrency/correctness,\nAPI/docs/ASD-STE100, tests/performance). I fixed their findings:\n- An arc-swap first-use allocation could make the merged-path zero-alloc\ntest flaky. It now does a warm-up read first.\n- Some tests could pass when a read returned nothing. They now assert\nthe counts.\n  - The proptest now checks both layers and checks the labelled order.\n  - The `AletheiaDB` test now runs with maintenance off.\n- New tests: the blocking-fallback path, attempts that append different\nlengths, and a racing-publisher test.\n  - The guard helpers are now `pub(crate)`.\n  - I fixed the stale ADR claim and rewrote the docs in STE.\n\n## Tests\n\n- `tests/adjacency_into_alloc.rs`: counting global allocator, zero\nallocations on the merged, frozen and tombstone paths; `Vec` reads keep\none allocation; append semantics; unknown node/label; model-based\nproptest.\n- `apply_gate.rs`: retry and blocking-fallback truncation.\n- `incremental_adjacency.rs`: publish-window de-dup through\n`append_edge_ids`.\n- `current/tests.rs`: `_into` under an armed gate with a racing\npublisher.\n- `vector/temporal`: the spent-retries fallback, its trim, and its error\npath.\n\nVerus is not used in this repository. A model-based proptest covers the\ncontract.\n\nNot in scope: `_into` forms for `ReadTransaction` / `GraphView` (trait\nchanges) and `Snapshot` (historical path).\n\nhttps://claude.ai/code/session_01MxDNjq5dZGKLG1uURakceg\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-11-30T10:09:12-06:00",
          "tree_id": "9928592bea1f4dc952cd0ddca070b03bc61b4efc",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/04014a2d9fa903af7e4e4ed18bc2d77c669f7784"
        },
        "date": 1796055748041,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 155.2021756955644,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 16.550587225016315,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 207.52155509580564,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 162.61364214011328,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 211.39157427409344,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 348458.7450277457,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}