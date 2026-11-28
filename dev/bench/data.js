{
  "lastUpdate": 1795894618324,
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
          "id": "ba0af6ed25eb02b5074dd9c088be74849ab25924",
          "message": "fix(wal): commit-path abort record for post-append commit failures (#3799) (#3891)\n\nCloses #3799. See [ADR-0062](docs/adr/0062-commit-path-abort-record.md).\n\n## Problem\n\nA commit that failed after `log_operations_to_wal` left its frame where\nthe flusher could still write it, so recovery replayed a transaction\nwhose caller got an error. Note: #3413 did **not** add an `AbortTx`\nrecord, although several docs said so. This PR adds it and corrects\nthose docs.\n\n## What changes\n\n| Failure site | Live state | Abort record | Fence |\n|---|---|---|---|\n| A: commit step inside the append (register timeout, sync flush error)\n| not applied | yes | no |\n| B: `apply_changes` | partly applied, not published | yes | yes |\n| C: `wait_for_flush` | applied **and published** | **no** | no |\n\n- New WAL op `AbortTx { tx_id, begin_lsn }` (tag 14). It is keyed by\n`BeginTx` LSN because tx ids restart per process.\n- `recovery::drop_aborted_frames` removes aborted bands before frame\nresolution. Crash recovery, PITR (`parse_bands`, `compute_window`), and\nthe replica applier all use it.\n- The commit path writes the record **after** it releases the commit\nclock and the changefeed slot.\n  - `Synchronous` waits on the record's own completion handle.\n  - `GroupCommit` waits for the record's epoch.\n  - `Async` and `AsyncBatched` report the record as not confirmed.\n- A `WalError` now says either \"Transaction aborted: the abort record is\ndurable\" or \"The durability status is UNKNOWN\".\n- **Site C is deliberately excluded.** The writes are already visible,\nso other transactions can commit on top of them. Dropping the band at\nrecovery would leave them with dangling references. The error now says\nwhy the outcome stays UNKNOWN.\n- **Divergence fence (site B).** It is set inside `apply_changes` while\n`historical.write()` and the commit clock are still held. While it is\nset:\n- commits, `persist_indexes`, `backup`, and encryption enable/disable\nrefuse with `FailedPrecondition`;\n- the persistence worker skips its cycles, the manifest update, and the\nshutdown persist.\n- **Vectors are checked before the WAL append.** A wrong dimension, NaN,\nor infinity is now rejected next to the #3413 guards, so a caller-made\nerror cannot fence the database (round-2 review finding).\n- The #3798 coordinator text and docs are updated: `group_commit.rs`\nheader, `docs/WAL.md`, CHANGELOG, `docs/guides/mcp-query-tool.md`,\n`CLAUDE.md`, and the `apply_batch` MCP tool description.\n\n## CI fixes in this PR\n\n- **Security Audit: `cargo audit` is clean with no ignores** (was 43\nadvisories plus 4 ignores).\n  - Version bumps:\n    - `rmcp` 2.1 → 3.12 (small adapter change in `src/mcp/server.rs`);\n    - `embed_anything` 0.6.7 → 0.7.1 and candle → 0.11.1;\n- `autumn-web` 0.6 → 0.11 in `aletheia-server` and the spike (no code\nchange; MSRV 1.97).\n- Semver bumps: quinn, rustls, rustls-webpki, url, webpki-roots, zstd,\npulldown-cmark, ctutils.\n- Vendored with a minimal patch via `[patch.crates-io]`, where upstream\nexact-version pins blocked a fix:\n    - `vendor/docx-rust` 0.1.8 moved to zip 9;\n- `vendor/processors-rs` 0.7.1 moved to pdf-extract 0.12 (lopdf 0.42).\n  - Removed every ignore from `ci.yml` and `.cargo/audit.toml`.\n- **Python 3.9 wheel test** now runs on `ubuntu-24.04`, because\n`ubuntu-latest` (26.04) has no 3.9 build. The check name is unchanged.\n\n## Format / compatibility\n\nThere is no WAL version bump: a healthy WAL never holds the record. A\nbump would need new numbers across the v15 gap and the v16 keyversioned\ncontainer. **Downgrade is not safe** after a WAL holds the record: an\nolder binary reads a final record as a torn tail and replays the band.\nThis is documented in the ADR, WAL.md, and CHANGELOG.\n\n## Tests (red → green)\n\n- Codec round trip, truncated payload, pre-v7 rejection, proptest\nstrategy.\n- Resolver and `drop_aborted_frames`: band only, tx_id/LSN mismatch,\nlone record, position/duplicates, torn band ending at a control op or\nlegacy entry.\n- PITR: band not replayed or counted; window edge.\n- Replica: same-batch skip; later-batch limit is pinned and logged.\n- `append_abort_record` in Sync, GroupCommit, and Async modes.\n- Integration (`abort_record_tests.rs`), each with a full-WAL-replay\nreopen and on-disk frame/abort checks:\n  - site A, site B (partial apply, GroupCommit and Sync);\n  - site C not aborted;\n  - unconfirmed outcome, empty transaction;\n  - bad vector rejected with no fence.\n- Local results:\n  - `cargo test --lib` with the CI feature set: 5977 passed.\n  - Integration suites: MCP, WAL, recovery, PITR, backup.\n  - `cargo test -p aletheia-server -p aletheia-autumn-spike`: passed.\n  - `embeddings_reexport`: passed.\n- Clippy `-D warnings` (CI features, `embeddings`, and the server\ncrates) is clean, and fmt is clean.\n\n## Review\n\nThere were two agent review rounds (concurrency, recovery/format, tests,\ndocs/STE); their findings are fixed. Documented windows that remain\n(candidates for a follow-up issue):\n\n- A replica that applied a band before its abort record arrived keeps\nit. It logs this but does not refuse promotion.\n- The worker and the `persist_indexes` vector/temporal-adjacency writes\nread live state. They re-check the fence before each write, but a failed\napply between the check and the write can still reach that file.\n- A site-B error that is not a `WalError` keeps its type. The outcome\ngoes to the diagnostic log, and the next call explains the fence.\n\n🤖 Generated with [Claude Code](https://claude.com/claude-code)\n\nhttps://claude.ai/code/session_01MxDNjpDnAR3g1eEnp3LjAb\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-11-28T13:25:15-06:00",
          "tree_id": "dad526f1f6b39e8a8e1b940b4f592d6626f71867",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/ba0af6ed25eb02b5074dd9c088be74849ab25924"
        },
        "date": 1795894618323,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 128.3478555268724,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 13.042428480449093,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 170.9911265294353,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 140.264530568814,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 174.9662561873456,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 273622.95995688223,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}