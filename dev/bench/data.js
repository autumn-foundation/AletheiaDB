{
  "lastUpdate": 1797217927171,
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
          "id": "337f2186820fc0be694dc0ee8b14763a816acf3a",
          "message": "🛡 Warden: drop an erased subject's unique-constraint reservations (crypto-shred leak, constraint index) (#4034)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5R42zK38oUQLXxwnYtv1Z8pC)_\n\n## 🎯 Surface\nCrypto-shred erasure (`erase_subject`) vs the unique-constraint\nreservation index. Reachable through the Rust API, MCP `create_node` /\n`update_node` / `apply_batch`, and the daemon's REST and MCP-over-HTTP\nwrite routes.\n\n## 🕵️ Threat model\nAn attacker holding a **writer** key can confirm the erased value of a\ncrypto-shredded property (for example the email of a user who asked to\nbe erased) and learn which node held it. They do it through\n`create_node` / `update_node` on a label with a unique constraint, after\nan admin erased the subject. No restart is needed, and the operator\nfollowed `docs/guides/crypto-shred.md` (designate at creation, write,\nerase).\n\n## 🧪 Reproduction\n`tests/warden_crypto_shred_unique.rs`, committed first (b5a7a1e6). It\nfails on trunk 9b41b36:\n\n```\nerased_whole_node_value_is_not_confirmed_by_create ... FAILED\n  erased value still reserved: a writer's guess \"warden-erased-user@sentinel.invalid\"\n  is refused as owned by node NodeId(0) (erased node NodeId(0))\nerased_property_value_is_not_confirmed_by_update ... FAILED\ndeleted_then_erased_value_is_not_confirmed ... FAILED\nerased_value_is_not_confirmed_through_mcp_create_node ... FAILED\n  {\"error\":{\"code\":\"CONSTRAINT_VIOLATION\",\"details\":{\"existing_node_id\":0,\"label\":\"User\",\n   \"property\":\"email\",\"value\":\"warden-erased-user@sentinel.invalid\"}, ...}}\n```\n\n## 🔎 Root cause\n`check_constraints` (`src/api/transaction/write/constraint.rs`) runs on\nthe plaintext buffer before `seal_buffer`\n(`src/api/transaction/write.rs`). So\n`ConstraintRegistry.reservation_index` holds `(label, property,\nplaintext) -> NodeId`. `erase_subject` (`src/db/crypto_shred/api.rs`)\ndestroys the key but never touches that index. Update and delete compute\nthe released key from the *sealed* stored value, so an earlier plaintext\nvalue, or a node deleted before the erase, stays reserved too.\n\n## 🩹 Fix\n`AletheiaDB::erase_subject` is the one erase entry point (MCP, HTTP and\nCLI all call it). After erasing, it drops every reservation whose owner\nand property the subject's designation seals. The drop runs after the\nkeyring lock is released, with no write-path lock held. A reservation\nstays when current storage still holds that exact value in clear: that\nis a value written before the designation, which is outside the erasure\nboundary and stays unique. New `ConstraintRegistry::{reservations_where,\nrelease_if_owned}`. The guide (honest limits, item 9) and CHANGELOG are\nupdated.\n\n## ✅ Verification and re-attacks\n- All 7 tests in `warden_crypto_shred_unique` pass. They cover blast\nradius (an unsealed key and another subject's values stay unique), an\nactive subject staying unique, and a pre-designation clear value staying\nunique.\n- `uniqueness_constraints`, `schema_constraints`,\n`documentation_validation`, `module_layout` and the lib\ncrypto-shred/constraint tests pass. The full `cargo test` with the\njust-test features is green except `havoc_flush_deadlock` and\n`regression_flush_corruption`, which always fail when the sandbox runs\nas root.\n- clippy `-D warnings` with the CI feature set is clean.\n- Re-attacks after an erase: property index lookup, Cypher `WHERE\nn.email = ...`, Cypher RETURN, `list_nodes` and `get_node_history` all\nread sealed storage and answer the erased marker or no match. The\nconstraint index was the only place still holding the plaintext.\n- Changefeed SSE / `await_changes` were also mapped: there is a\nper-principal quota and a global cap, and the wait is event-driven. No\nfinding there.\n\n## 📡 Blast radius\nv0.4.0 and trunk. Exploiting it needs a writer key, a unique constraint\non a designated property, and a guess of the value. The leak lasts until\nrestart, because the index is then rebuilt from sealed bytes.\n\n## 📜 Compatibility\nNo format, route or response change. After an erase, a new write may now\ntake an erased value instead of being refused.\n\nFollow-up gaps found along the way (functional, not security; not fixed\nhere):\n- An active subject's unique values lose their uniqueness on restart,\nbecause the index is rebuilt from ciphertext.\n- An update or delete of a designated node leaves the old plaintext\nreservation in place.\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-13T20:48:17-06:00",
          "tree_id": "39a7eaf2575882aa4a247626c8a7838958c3dc28",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/337f2186820fc0be694dc0ee8b14763a816acf3a"
        },
        "date": 1797217927171,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 157.512636692629,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 16.323845078577932,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 155.26264078983453,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 141.6529365182845,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 159.53025808782024,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 347040.1540020433,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}