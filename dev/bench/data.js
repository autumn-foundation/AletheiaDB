{
  "lastUpdate": 1795939142037,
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
          "id": "dd19030ab21747f7d39f6e2b5928e87d4cfd1d76",
          "message": "fix(wal): lower group-commit probe ladder cap to 2ms (#3803) (#3896)\n\nCloses #3803.\n\n## Summary\n\n`GroupCommitCoordinator::lock_state` polls a contended lock with sleeps\nof 50µs, doubling to a cap. A waiter at the cap can sleep through a\nfreed lock for one full cap. This PR lowers the cap from 25ms to 2ms.\nThe semantics of `acquire_timeout_ms` do not change; the overshoot past\nthe deadline is now at most 2ms.\n\n## Measurements (4-core runner, two runs each)\n\n| Measurement | 25ms cap | 2ms cap |\n|---|---|---|\n| `register_transaction_contended/64` time per call | 23.4-23.8ns |\n19.9ns |\n| `register_transaction_tail/64` p99 | 490-492µs | 521-529µs |\n| `register_transaction_tail/64` max | 3.6-7.4ms | 3.7-4.6ms |\n| `register_transaction_tail/8` max | 1.9-3.3ms | 1.6-2.1ms |\n\nA standalone model with 64 threads and no work outside the lock gave max\nwaits of 77-200ms at 25ms, and 2-4x lower throughput. 2ms made the max\n3-6x lower.\n\nThe p99 does not depend on the cap. The first sleeps (50-200µs) set it.\nToday the commit path serializes on `current_timestamp`, so contention\nis low. Measure again after #3804.\n\n## Planning\n\n- **Options:** lower the cap; more yields before sleeping;\n`parking_lot::Mutex::try_lock_for`; wake-on-release hand-off; adaptive\ncap.\n- **Reverse brainstorm (how to make the tail worse):** a long cap, no\nwake on release, measure only the mean, test only 8 threads. Each one\nmaps to a fix or a measurement here.\n- **Six hats:** facts from the model and bench; risks: `parking_lot`\ndrops lock poisoning and needs a new Condvar; more yields hurt the\nbarging case; timing tests are flaky. Benefit: a one-constant change on\nthe contended path only. Rejected: `parking_lot` (API change), extra\nyields (mixed results).\n\n## TDD\n\n- **RED:** `test_probe_ladder_cap_is_at_most_2ms`;\n`test_waiter_at_ladder_cap_takes_freed_lock_quickly` (median\nrelease-to-acquire gap 13.2ms at 25ms, limit 6ms).\n- **GREEN:** cap 25ms → 2ms.\n- **REFACTOR:** extract `next_probe` (saturating); add\n`test_probe_ladder_schedule` and a proptest.\n\n## Review fixes (3 agents: correctness, bench method, docs/design)\n\n- Timing test: 9 hold times spread over one 25ms sleep; ignored off\nLinux (timer coalescing). Stable on a saturated 4-core box.\n- Tail bench: memory is bounded to the last sample, integer\nnearest-rank, no copies in the timed region, no throughput figure, and\nthe output shows the core count.\n- Docs: model numbers are labeled as model numbers; corrected the\n`parking_lot` reason; STE wording.\n\n## Checks\n\n- `cargo fmt --all -- --check`\n- CI clippy (`--all-targets --features\n\"config-toml,mcp-server,sharding-rpc,simulation\" -D warnings`)\n- `cargo test --lib`: 4722 passed, 0 failed (before the trunk merge);\n`storage::wal` 362 passed after it\n\n🤖 Generated with [Claude Code](https://claude.com/claude-code)\n\nhttps://claude.ai/code/session_01MxDNjppR1Gsh8sa3A3aVAU\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-11-29T01:48:10-06:00",
          "tree_id": "91b69fe0e99e51bdc872bfe14856e9b529e2147e",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/dd19030ab21747f7d39f6e2b5928e87d4cfd1d76"
        },
        "date": 1795939142037,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 155.90175334848877,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 17.208217018818356,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 207.59534141078464,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 173.4203107492488,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 237.56884721754133,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 350978.66189282265,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}