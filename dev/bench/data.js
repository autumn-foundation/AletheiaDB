{
  "lastUpdate": 1797636139798,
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
          "id": "fe99ac5d25dcc5acd5a902fc22c6eaa6902bd061",
          "message": "🛡 Warden: catch at-rest edits to a version's interval end (missed tamper, provenance hash chain) (#4078)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5R9ZJMMef6ipwoZWT3HJMJru)_\n\n## 🎯 Surface\nProvenance hash chain (ADR-0057, #3351): `verify_chain`, `aletheia\nverify`, MCP `verify_chain`. The chain is opt-in.\n\n## 🕵️ Threat model\nSomeone who can write the database's data directory while it is at rest\n(a storage admin, a backup custodian, or a compromised volume, which is\nwho the chain is meant to catch) rewrites\n`indexes/temporal/versions.idx`. That file is protected only by a\nCRC-32, which they recompute. The database is then reopened normally.\nAfter the edit, history answers differently, but `verify_chain` still\nreports PASS. The operator did nothing the guide warns against.\n\n## 🧪 Reproduction\n`tests/warden_chain_interval_tamper.rs` (commit 02021720, RED). Each\ntest:\n1. writes through the public API;\n2. edits the persisted temporal index with the public\n`load_temporal_index` / `save_temporal_index`;\n3. reopens the database;\n4. asserts that the edit changed a temporal read;\n5. asserts that `verify_chain` fails.\n\nOn trunk `f639046`:\n\n```\nundoing_a_future_dated_node_retraction_on_disk_fails_verification: ChainVerification { passed: true, head_seq: 2, ... transactions_checked: 2 }\nundoing_a_future_dated_edge_retraction_on_disk_fails_verification: ChainVerification { passed: true, head_seq: 4, ... transactions_checked: 4 }\nending_a_live_node_on_disk_fails_verification:                    ChainVerification { passed: true, head_seq: 1, ... transactions_checked: 1 }\nopening_a_transaction_time_gap_on_disk_fails_verification:        ChainVerification { passed: true, head_seq: 2, ... transactions_checked: 2 }\n```\n\n## 🔎 Root cause\n- `src/db/chain_source.rs` `normalize_immutable` kept `valid_to` in the\nleaf only for a \"born-closed\" version, meaning `valid_to <=\ntransaction_from` or a tombstone. A future-dated retraction\n(`retract_node` / `retract_edge` allow up to a year ahead) and the open\nend of a live fact were never hashed.\n- `src/provenance_chain/verify.rs` `check_timeline_consistency` read\n`transaction_to` from the normalized input, where it is always `None`.\nIts transaction-end checks never ran.\n\n## 🩹 Fix\n- `VersionSource::fetch_stored_ends` returns the stored ends. It\ndefaults to `None`, so other sources are unchanged; the database source\nanswers from the stored version. Each sealed version's `transaction_to`\nmust now equal the next sealed version's leaf-bound `transaction_from`.\nStructural carry-forward versions can sit between two sealed versions,\nso the check compares consecutive sealed versions rather than following\n`prev_version_id`. (e0fa7225)\n- `normalize_immutable` now keeps `valid_to`. Since #3504, a\nsupersession leaves the earlier valid interval open, so `valid_to` is\nfixed when the version is written. (b20cabd7)\n\n## ✅ Verification and re-attacks\n- All five tests in the new file pass. The fifth,\n`untampered_mixed_history_still_verifies_after_reopen`, checks that a\nclean history still verifies before and after a reopen. It covers\nupdates, a backdated update, a create with a past valid time, future and\ncurrent retractions, deletes, a cascade, edge updates and two updates in\none transaction.\n- The existing chain tests pass: lib `chain` (124),\n`provenance_chain_integration`, `cli_verify_audit`, and lib\n`crypto_shred`.\n- Clippy with CI's feature list passes with `-D warnings`.\n- Full `cargo test --features\nconfig-toml,mcp-server,sharding-rpc,simulation,cypher`: 9,350 passed. 2\nfailed, both known to fail when the sandbox runs as root, and they fail\non trunk too: `havoc_flush_deadlock` and `regression_flush_corruption`.\n- Variant sweep: every tier the verifier reads goes through the same\nleaf and the same timeline check. That covers hot storage, the Redb cold\ntier, `.albk` restore and checkpoint recovery. The other leaf fields are\nalready covered by `src/db/chain/tamper_tests.rs`.\n\n## 📡 Blast radius\nIntegrity only: the tamper-evidence guarantee failed, and the bug gives\nno read or write access. Affected: 0.2.0 through 0.5.0 with the chain\nenabled.\n\n## 📜 Compatibility\nA chain sealed by 0.5.0 or earlier that holds a future-dated retraction\nwill report that version as broken, because its sealed leaf has no\n`valid_to`. To clear it, check that the retraction is genuine, rebuild\nthe chain, and export a new anchor. The provenance hash chain guide and\nthe CHANGELOG `[Unreleased]` Security entry describe these steps. Mark\nchose this over adding a new chain log format that only new chains would\nuse.\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-18T17:04:01-06:00",
          "tree_id": "51fd6f50b3ee6f33f30426259ea9afffcbbd8528",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/fe99ac5d25dcc5acd5a902fc22c6eaa6902bd061"
        },
        "date": 1797636139797,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 339612.72939923423,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 17.30185376874239,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 159.28189598469064,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 140.4901929648685,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 154.70855510318552,
            "unit": "ns"
          },
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 155.72847578951064,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}