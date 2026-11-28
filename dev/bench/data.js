{
  "lastUpdate": 1795905204111,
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
          "id": "2c5b2dd8959639054336f83a51e96c1a2a526dad",
          "message": "fix(wal): typed retriable WAL backpressure timeout (#3800) (#3893)\n\nCloses #3800.\n\n## Summary\n\nA ring-buffer-full append timeout (#3798) returned\n`StorageError::WalError`. MCP and HTTP mapped it to `INTERNAL` /\n`retriable: false`. The timeout is retry-safe: the entry that timed out\nis not in the WAL, and a framed prefix has no `CommitTx`, so recovery\ndiscards it.\n\n- New `StorageError::WalBackpressureTimeout(WalBackpressureTimeout)`\nwith `stripe`, `waited_ms`, `bound_ms`, `batch_len`, `entries_placed`,\n`ring_capacity`, `drainer`, `flusher_healthy`. New public `WalDrainer`\nenum (`BackgroundFlusher`, `BlockedFlusher`, `CallingThread`).\n`StorageError` is now `#[non_exhaustive]`.\n\n| Case | Error | MCP / HTTP |\n|------|-------|------------|\n| Ring full, flusher healthy | `WalBackpressureTimeout` | `UNAVAILABLE`\n/ 503 + `Retry-After`, `retriable: true` |\n| Ring full, `is_healthy()` false | `WalBackpressureTimeout` |\n`INTERNAL` / 500, `retriable: false` |\n| Batch can never fit (nothing drains during the append) |\n`CapacityExceeded`, at once | `FAILED_PRECONDITION` / 412, `retriable:\nfalse` |\n\nMCP and HTTP use the same `details` builder.\n\n### Bugs fixed on the way\n\n- **Synchronous-mode wedge.** A timed-out batch left its prefix in the\nring, and nothing drained it, so every later append also timed out.\n`ConcurrentWalSystem` now drains and flushes the ring after the timeout.\nIf that flush fails, the result is `WalError` with durability UNKNOWN.\n- **30 s stall on an unfittable batch.** In `Synchronous` mode, and on\nthe group-commit commit path, nothing drains the ring during the append.\nThe commit path holds `commit_membership`, which the flusher needs. A\nbatch larger than the ring waited the full bound under the commit clock,\nthen failed. It now fails at once, before it takes an LSN.\n\n### Follow-ups filed (they existed before this PR)\n\n- #3897: an LSN hole from a failed append stops the replication feed.\n- #3898: a group-commit commit that is blocked on a full ring stops the\nflusher for the full bound.\n- #3899: the HTTP AQL write path and the Python SDK drop the #3234\nclassification.\n\n## Planning notes\n\n- **Brainstorming:** a dedicated variant (chosen); a `retriable` flag on\n`WalError` (rejected); message sniffing (rejected in the issue).\n- **Reverse brainstorming:** \"mark every timeout retriable\" fails for an\nunfittable batch and for a dead flusher. \"Leave the prefix in the ring\"\nwedges Synchronous mode: a probe test confirmed this on trunk.\n- **Six hats:** facts (one producer, five append entry points); risks\n(breaking `match`es, documented); value (callers can back off and retry\nwithout a page).\n\n## TDD\n\n- RED: the wedge tests failed on trunk. The new-type tests did not\ncompile.\n- GREEN: the variant, the classification, the ring drain.\n- REFACTOR and review: four review agents (concurrency, recovery and\nretry safety, error contract, tests and docs). Their findings gave the\nfail-fast check, `BlockedFlusher`, `flusher_healthy`, the flush-failure\npath, `Retry-After`, and more tests.\n\n## Tests\n\n- `core::error`: transient rule, drainer rule, Display text, `details`\nshape.\n- `wal::concurrent`: typed fields on every bounded path; unfittable\nbatches fail fast with no LSN or residue; a closed buffer stays\n`WalError`.\n- `wal::concurrent_system`: transient timeout, then the retry succeeds;\nanother writer's handle completes; single-entry path; flush failure\ngives durability UNKNOWN; GroupCommit commit path reports\n`BlockedFlusher`.\n- `mcp::error` / `http::error`: pins for every class, MCP/HTTP parity,\n`Retry-After`.\n- `tests/wal_backpressure_retry.rs`: Synchronous and GroupCommit end to\nend, under a watchdog. The unfittable transaction fails fast, a later\ntransaction commits, and a full WAL replay keeps only the later one.\n\nRun locally: full lib suite (6101 passed) with\n`config-toml,mcp-server,sharding-rpc,simulation,cypher,http-server`; the\nWAL integration suites; clippy `--all-targets -D warnings`; `cargo fmt`.\n\n## Docs\n\n`docs/WAL.md` (retry table and guidance, known limits),\n`docs/guides/mcp-query-tool.md`, `docs/CONFIGURATION.md`, `CHANGELOG.md`\n(Breaking, Changed, Fixed).\n\n🤖 Generated with [Claude Code](https://claude.com/claude-code)\n\nhttps://claude.ai/code/session_01MxDNjmxa4zHe2hbfzyKAFM\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-11-28T16:10:35-06:00",
          "tree_id": "8685f191859bae0c76921a39763fb435004b70a2",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/2c5b2dd8959639054336f83a51e96c1a2a526dad"
        },
        "date": 1795905204110,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 153.83614867839458,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 16.91389312459907,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 207.21157266668277,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 173.58640333555584,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 240.34359249767732,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 350610.84905311174,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}