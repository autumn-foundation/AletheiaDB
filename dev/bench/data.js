{
  "lastUpdate": 1796047752724,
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
          "id": "c6eb0fb139b08877f30a071256014f9f1cd6ae7c",
          "message": "fix(replication): skip recorded LSN holes so a failed append no longer stops replicas (#3897) (#3904)\n\nCloses #3897.\n\n## Problem\n\nA failed WAL append (backpressure timeout, serialization failure,\nsingle-op timeout) reserves LSNs that are never written. The feed\nshipped only the dense LSN prefix, so such a hole stopped every replica\nfor good, with no error.\n\n## Fix\n\n- **Hole ledger** (`src/storage/wal/lsn_holes.rs`). An RAII\n`LsnReservation` on every append path records reserved-but-unplaced\nLSNs, also on `?` returns and panics. Only recorded holes are *settled*.\nNo other gap is skipped: an entry still in a stripe ring, or history\nthat this WAL does not hold after a promotion or truncation.\n- **Durable holes.** Holes persist to `{wal_dir}/lsn_holes.json` (atomic\nwrite). At startup they are untrusted until `seal(seed)` runs. `seal` is\na `Once`, called after allocator seeding and before the first\nallocation. It clips restored holes to `< seed`, because those LSNs can\nbe reused, and it rewrites or deletes the file. Promotion clears the\nledger.\n- **Fewer holes.** The entry size check now runs before LSN allocation,\nso an oversized entry takes no LSN.\n- **Feed** skips only recorded holes, and only when an entry follows the\nhole. Skips go in the new `FetchOutcome::Entries::skipped:\nVec<LsnRange>`.\n- **TCP protocol v2.** The server negotiates `min(client, server)`. v2\nsends an optional `\"skipped\"` header key, only when non-empty. A v1\nclient gets the old dense prefix. The header budget counts only skips\nsent with packed entries.\n- **Replica** accepts only declared skips that are non-empty, in order,\nand end at an entry. It tracks the next LSN to request explicitly.\n- **Bounded memory.** Holes below the lowest retained LSN are pruned.\nThe ledger is capped at 4096 holes and logs once on eviction.\n\nRationale and rejected alternatives:\n[ADR-0067](docs/adr/0067-replication-feed-skips-recorded-lsn-holes.md).\nTrunk took 0065 (#3898) and 0066 (autumn-web 0.11) while this PR was\nopen, so this ADR was renumbered twice.\n\n## Planning summary\n\n- **Brainstorm:** durable gap record in the WAL (format change),\nin-memory ledger + floor, persisted ledger + explicit wire skips\n(chosen), filler entries, skip-when-quiescent, health signal only.\n- **Reverse brainstorm (how to break it):** skip a transient gap, skip a\ntrailing hole reused after restart, skip history the WAL does not hold,\nunbounded ledger, header over frame cap, dangling skip after truncation,\n`pending.len()` LSN math, old/new peer mismatch. A test or a design rule\ncovers each one.\n- **Six hats:** facts = recovery already tolerates holes, the allocator\nre-seeds at max+1. Risk = wire change (versioned). Benefit = no WAL\nformat change. Process = RED → GREEN → REFACTOR → two review rounds.\n\n## TDD\n\n- **RED:** 26 new tests failed. The e2e replica stopped at LSN 5 behind\nthe hole, which is the reported bug.\n- **GREEN / REFACTOR:** all pass. Full lib suite: 4829 passed.\nReplication and WAL integration suites pass. Clippy is clean on the CI\nfeature set.\n- **Key tests:** a timed-out commit, then a retry and later writes, then\na replica that catches up (in-process, TCP, and after a primary\nrestart); two holes; replica resume across a hole; a promoted replica\nnever skips history it does not hold; promotion clears old holes; a v1\nclient over the wire; proptest models for the ledger and for feed output\nvs the replica check.\n- **Benchmark** (`durability_modes` single-transaction latency, trunk vs\nbranch): no significant change (synchronous −4.3%, p = 0.07; async\nwithin noise).\n\n## Review\n\nThree parallel reviewers (primary concurrency, protocol/applier,\ntests/docs) and one second-round reviewer. Fixed findings:\n- The initial \"floor\" design was unsafe after promotion or truncation.\nReplaced by persisted recorded holes.\n- The TCP header budget over-counted skips.\n- Version-1 clients would have regressed. Fixed with protocol v2\nnegotiation.\n- Vacuous asserts, a log call inside the lock, the prune fast path, the\nseal rewrite failure path, and doc accuracy.\n\n## Breaking change\n\n`FetchOutcome::Entries` has a new field, `skipped`. Code that builds it\nor destructures it without `..` must change. New public type:\n`LsnRange`. `PROTOCOL_VERSION` is now 2.\n\n## Residual\n\n- A crash between a failed append and its sidecar write loses that hole.\n- Entries that a failed flush drops are not recorded.\n\nA replica waits at these gaps, as before.\n\n🤖 Generated with [Claude Code](https://claude.com/claude-code)\n\nhttps://claude.ai/code/session_01MxDNjppUUqQCE9JDecBw4u\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-11-30T08:00:00-06:00",
          "tree_id": "3464380e08885670ab136d270e751a665416b199",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/c6eb0fb139b08877f30a071256014f9f1cd6ae7c"
        },
        "date": 1796047752723,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 137.79585652655555,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 13.273135597595113,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 172.4620171144145,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 139.04206593137354,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 175.50691879812194,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 266138.9278147414,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}