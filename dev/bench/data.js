{
  "lastUpdate": 1797217096877,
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
          "id": "beda16b4dd11c3e97490969046cc31d2f53313e6",
          "message": "🗃️ Ledger: wake the Async WAL flusher on a full stripe (backpressure naps 30,258→37, build 34 s→0.09 s) (#4032)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5R7zYwc2wFpt5N6gpvR56VV3)_\n\nIn `DurabilityMode::Async`, a writer whose WAL stripe was full slept\nuntil the background flusher's next timer tick, and it held the\n`current_timestamp` commit lock the whole time. Nothing woke the\nflusher. So one writer thread committed at most one stripe (1,024\nentries) per `flush_interval_ms`. That is about 340 write transactions\nper second at a 1 s interval, and about 3,400 with the `bulk_import()`\npreset. The docs promise 10,000+ tx/sec. With this change, a full stripe\nwakes the flusher.\n\n## 🎯 Workload\n`examples/ledger_asof_traversal_workload.rs` (new). It builds a\nproduction-shaped bi-temporal graph through the public write API in\nAsync mode, then runs AQL `AS OF` traversals on it:\n- **Nodes:** two labels; version skew (every 50th node has 60 versions,\nthe rest 1 to 8); renames; valid-time deletes.\n- **Edges:** power-law `KNOWS` edges (hubs and leaves) created over 30\nvalid-time days; three weight updates on every 5th edge, a retraction on\nevery 7th, an outright delete on every 11th of the rest.\n- **Write side:** one writer thread, one transaction per call, 3 WAL\nentries per write. `LEDGER_MODE=write` builds the fixture and prints the\nWAL work counters.\n\nThe run started as a profile of the read side, AS OF traversals. Those\ncosts turned out diffuse (findings below). While building the fixture, I\nnoticed the build was 95% idle: 1 min 47 s of wall time for 5.7 s of\nCPU. `strace` showed one `clock_nanosleep` per write, and `gdb` put it\nin `WalRingBuffer::append_blocking_until`, called from the commit path.\n\n## 📈 Profile\n- **Write side:** before the fix, every write napped 2.5 times on\naverage at a 1 s interval (30,258 naps for 11,963 writes). The flusher\nran 35 cycles in 34 s, one per tick, so the build was bound by the\ntimer, not by work.\n- **Read side** (callgrind, 3k nodes, 600 statements, 101.1M Ir): the\nhub-incoming statement is 68.6%. Costs are diffuse: parse 13.8%, plan\n5.8%, far-node reconstruction 16.6%, `RETURN` projection ~14%, edge\nvisibility 9.1%. Details are in\n`docs/performance/ledger/asof-traversal.md`.\n\n## 🧭 Plan\nNo plan change. This is a write-path fix.\n\n## 💡 Hypothesis\nMechanism: `ConcurrentWal::get_stripe` gives each thread its own\n1,024-entry ring, and in Async mode only `BackgroundFlusher::run` drains\nit, after `FlushNotifier::wait_timeout(flush_interval)`. The\ngroup-commit path already wakes the flusher when the ring has no room\n(`lock_membership_with_room`, #3898). The Async path never calls\n`notify`, so a full stripe waits for the next tick. While it waits,\n`current_timestamp` is held (`src/api/transaction/write.rs`), so every\nother writer queues behind it.\n\n## 🔧 Change\n- `ConcurrentWalSystem::new` installs `FlushNotifier::notify` as a drain\nwaker on the `ConcurrentWal`, in **Async mode only**.\n- An append whose drainer is `WalDrainer::BackgroundFlusher` calls the\nwaker before each nap on a full stripe. This goes through the new\n`WalRingBuffer::append_blocking_until_waking` and\n`WalStripe::append_blocking_until_waking`; the old functions forward to\nthem with a no-op waker.\n- `notify` takes only the notifier's own leaf mutex, which the flusher\nnever holds while it drains. So the change adds no lock-order edge, and\nthe lock order is unchanged.\n- `GroupCommit` and `AsyncBatched` are unchanged. Their commit frames\nalready wake the flusher, and their flush cycle fsyncs.\n`tests/wal_stall_diagnosability.rs` relies on the GroupCommit timer and\npasses unchanged.\n- New work counter `ConcurrentWalSystem::backpressure_naps()` (summed\nper stripe in `WalRingBuffer::blocked_naps`). It counts appends that\nfound their stripe full and napped. `AletheiaDB::__test_wal_counters()`\nexposes it to the harness.\n- No index, no on-disk format change, no default change.\n\n## 📊 Measurement\nHarness `LEDGER_MODE=write`, same fixture, one writer. Before is trunk\n`9b41b36` plus the counter commit. The tool is the engine counter; wall\ntime is shown for context only.\n\n| Nodes | `flush_ms` | Writes | WAL entries | `backpressure_naps` before\n→ after | Flush cycles before / after | Wall before → after |\n|---:|---:|---:|---:|---:|---:|---:|\n| 1,000 | 1000 | 11,963 | 35,889 | 30,258 → **37** | 35 / 35 | 34.0 s →\n0.09 s |\n| 1,000 | 100 | 11,963 | 35,889 | 3,291 → **35** | 36 / 36 | 3.5 s →\n0.08 s |\n| 3,000 | 1000 | 36,697 | 110,091 | 95,120 → **108** | 108 / 108 | 107.0\ns → 0.34 s |\n| 3,000 | 100 | 36,697 | 110,091 | 9,936 → **119** | 108 / 108 | 10.7 s\n→ 0.40 s |\n| 6,000 | 100 | 73,928 | 221,784 | 19,964 → **228** | 217 / 218 | 21.7 s\n→ 0.73 s |\n\nNaps drop by 99.6% to 99.9% at every size. The flush-cycle count stays\nthe same, but before the fix each cycle came from the timer, and after\nit each cycle comes from a full stripe (about one per 1,024 entries).\nWAL bytes and fsyncs are unchanged in kind: the same entries are\nwritten, just sooner. Impact-floor criteria: a measured reduction in\nlock hold on the write path (the naps happen with `current_timestamp`\nheld), corroborated by wall time that is more than 2× lower.\n\n## ✅ Equivalence\n- `LEDGER_MODE=dump` at 1k nodes: 200,508 traversal statements over\nevery valid-time day, both valid-time-only and at 12 transaction-time\nmarks plus now, 1,530,445 rows. Digest `d803beba4d3e795f` before and\nafter.\n- `LEDGER_MODE=verify`: 7,722 statements checked against a model of the\nwrite schedule (edge creates, updates, retractions, deletes, renames), 0\nmismatches.\n- Durability only gets earlier: an entry reaches the segment no later\nthan before.\n- Existing tests pass unchanged:\n- `cargo test --lib --features\n\"config-toml,mcp-server,sharding-rpc,simulation,cypher\"`: 6,747 passed.\n- WAL and recovery test files: `durability_modes`, `recovery`,\n`wal_stall_diagnosability`, `wal_backpressure_retry`, `wal_tx_framing`,\n`wal_torn_tail_replay`, `wal_group_commit_recovery`,\n`wal_recovery_integration`, `wal_abort_framing`, `wal_config_reopen`,\n`open_durable`, `lsn_recovery_regression`, `regression_wal_replay`,\n`sentinel_wal_stripe`.\n- **RED:** commit 2 adds three tests (single appends, commit frames, a\nbatch wider than the stripe), each on a 4-slot stripe with a 1-minute\nflusher. On trunk all three hit the 5 s stall bound; after the fix they\npass. A ring-buffer unit test checks one wake per nap.\n- **Loom** (`tests/havoc_loom_wal_async_wake.rs`): a writer holds the\ncommit lock and overfills a 1-slot ring, and the flusher has no timer.\nOver every interleaving, each entry is drained once, in order, with no\ndeadlock. It passes unbounded (419 s); the checked-in run uses\npreemption bound 3. With the wake removed, loom fails the model\n(\"exceeded maximum number of branches\": the writer spins forever).\n- Not applicable to this change: tenant, namespace and RBAC scoping,\nsince the change is below the transaction layer.\n\n## 💸 Write cost\nNo index is added. The new counter costs one relaxed increment, and only\nwhen an append naps.\n\n## Read-side findings (no change shipped)\n- **Negative result:** I resolved `ProjectIterator`'s keys once instead\nof re-interning them per row. That measured -4.7% Ir overall and -7.6%\non the hub query, under the 20% floor, so I reverted it.\n- **Overlap:** the temporal-adjacency dedup set (~10% of the hub query)\nis already covered by open PR #3887.\n- **Plan cache:** the only single read-side cost that could clear the\nfloor is per-call parse+plan (about half of a leaf-probe statement).\nFixing that needs a prepared-plan cache, which is a feature decision.\n\n## 🔬 Reproduce\n```\ncargo build --profile bench --features cypher --example ledger_asof_traversal_workload\nLEDGER_MODE=write LEDGER_NODES=1000 LEDGER_FLUSH_MS=1000 target/release/examples/ledger_asof_traversal_workload\nLEDGER_MODE=dump  LEDGER_NODES=1000 LEDGER_FLUSH_MS=100  target/release/examples/ledger_asof_traversal_workload\nLEDGER_MODE=verify LEDGER_NODES=1000 target/release/examples/ledger_asof_traversal_workload\nRUSTFLAGS=\"--cfg loom\" cargo test --release --test havoc_loom_wal_async_wake\n```\nRun at commit `6aa5525` (baseline with counter) and at HEAD.\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-13T20:47:57-06:00",
          "tree_id": "33960728325441b53b7d9d4990d5923e25c9490a",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/beda16b4dd11c3e97490969046cc31d2f53313e6"
        },
        "date": 1797217096877,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 104.85292916361513,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 17.13108814467543,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 121.70330798075489,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 106.07630375100936,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 125.60536959127936,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 301986.551156115,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}