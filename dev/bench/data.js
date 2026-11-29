{
  "lastUpdate": 1795940047522,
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
          "id": "3d6dfe31ac46677ae6aa192ebe140f1088593e0f",
          "message": "fix(wal): bound foreground waits for the segment writer lock (#3804) (#3900)\n\nCloses #3804.\n\n## Problem\n\n`FlushCoordinator` holds its segment writer lock during all segment I/O,\nfsync included. Foreground callers (`ConcurrentWalSystem::flush`,\n`append_sync`, Synchronous `append_batch`/`commit`, key rotation) took\nit with an untimed `lock()`. On a hung volume they waited with no limit\nat zero CPU.\n\n## Fix\n\n- **`WriterLock`** (`src/storage/wal/writer_lock.rs`, `parking_lot`):\nrecords the holder site, thread token, phase (`locked`, `open`, `write`,\n`fsync`, `rotate`), and phase start time. An RAII guard resets them.\nRe-entry on the holder thread returns an error, not a deadlock.\n- **Bounded foreground acquisition**: `try_lock`, then `try_lock_until`.\nBound = existing `acquire_timeout_ms` (default 120 s, `0` = no bound).\nThis is deadlock detection, not an SLA.\n- **Forensic error** names the blocked site, the wait, the holder site\nand thread, the holder phase, and the time in that phase.\n- **Lock before drain**: `flush_drained` / `rotate_drained` drain the\nring buffer only after they hold the lock, so a timeout drains nothing.\nKey rotation does flush, seal, advance, and reopen in one acquisition.\n- **The background flusher stays unbounded.** Its #3798 heartbeat\nreports a stall.\n- **Counter**: `writer_acquire_timeouts()`.\n- **ADR-0064** (renumbered after trunk took ADR-0063).\n\n### Follow-on fixes from review\n\nA timed-out call returns `Err`, but its entries can still become durable\nlater.\n- `enable_unique_constraint` / `disable_unique_constraint` treated `Err`\nas \"not persisted\". After a failed flush they now buffer a\n**compensating record** (`Drop` after `Declare`, and the reverse). A\nper-database **DDL lock** makes sure a compensating record cannot cancel\na concurrent success.\n- Synchronous mode has no flush thread, so `shutdown()` now does **one\nbounded final flush**.\n- Error text says the durability status is UNKNOWN.\n- Stale \"#3804 = narrow the commit clock\" citations are corrected. That\nwork has no issue yet.\n\n## Process\n\n- Plan with brainstorming, reverse brainstorming, and six hats:\n`docs/plans/2026-11-28-3804-wal-writer-lock-bound.md`.\n- TDD: RED (8 failing tests, hang-detected), then GREEN, then REFACTOR.\n- Review: 4 parallel reviewers (concurrency, durability, tests,\ndocs/STE), then a round-2 reviewer on the fixes. All findings were\nfixed, except the pre-existing items below.\n\n## Tests\n\n- `writer_lock`: fast path, timeout text for every phase, budget `0`,\n`u64::MAX` budget, re-entry, reset after a panic, proptest for I1/I2.\n- `flush_coordinator`: stalled-fsync timeout with no drain and an\nelapsed-time check, rotation without drain/advance, rotation holder\nnamed, re-entry through the rotation closure.\n- `concurrent_system`: all 5 foreground sites in Synchronous mode,\nGroupCommit with the background flusher as holder, no entry lost after\nrelease, `0` = legacy wait, Synchronous shutdown flush.\n- `db::ops`: a failed enable/disable does not replay the wrong state; a\nretry after a failure survives recovery; a clean shutdown with no\nexplicit flush.\n- After the trunk merge: `cargo clippy --all-targets --features\n\"config-toml,mcp-server,sharding-rpc,simulation\" -D warnings` clean;\n`cargo test --lib` 4779 passed; WAL/recovery/constraint integration\ntests passed.\n\n## Bench\n\n`benches/wal_flush_coordinator.rs` (no fsync): a 1-entry flush goes from\n387 ns to 443 ns (phase clock reads). A 64-entry flush shows no\ndetectable change. A real flush includes an fsync, which is\nmilliseconds.\n\n## Out of scope (pre-existing, found in review)\n\n- Synchronous mode: if thread B drains thread A's handle-less frame and\nB's fsync fails, A's `commit()` can drain nothing and return `Ok`. The\nwindow is now smaller (A waits for the lock), but the gap is still\nthere.\n- GroupCommit: foreground drains run outside `commit_membership`, and a\nforeground `flush()` can return `Ok` while the background flusher holds\ndrained but unwritten entries.\n- Moving fsync out of the critical section (ADR-0064, alternatives).\n\n🤖 Generated with [Claude Code](https://claude.com/claude-code)\n\nhttps://claude.ai/code/session_01MxDNjpQnCouRo66GFAsQYd\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-11-29T01:49:06-06:00",
          "tree_id": "4ade5f188c0943deaffa28c77a9c76341619e4cd",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/3d6dfe31ac46677ae6aa192ebe140f1088593e0f"
        },
        "date": 1795940047521,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 159.32191628030844,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 18.08461438237156,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 213.88357071938532,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 166.96751558637087,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 213.35572257298293,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 356442.7750681744,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}