{
  "lastUpdate": 1797191504644,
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
          "id": "87e4e8ce4aed04f82747453489be9c14cf7ebb06",
          "message": "🛡 Warden: refuse daemon write and admin routes on a read-only replica (replica write, aletheia-daemon) (#4027)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RLme7rnRxwL3gdAoHEzfYM1)_\n\n## 🎯 Surface\n`aletheia-daemon` (crates/aletheia-server) REST routes on a node running\nas a read-only replica, plus unique-constraint DDL in the Rust API.\n\n## 🕵️ Threat model\nAn attacker who holds a **writer** key (or **admin** key) for an\n`aletheia-daemon` running as a replica (`[replication] primary = ...` in\n`ALETHEIADB_CONFIG`) can change the replica's durable state through\n`POST /constraints/unique`, `/vector/indexes`, `/namespaces` (writer)\nand `/admin/keys`, `/admin/keys/revoke`, `/subjects/designate`,\n`/subjects/erase` (admin). The operator did nothing wrong:\n`replication-guide.md` promises every write and admin surface on a\nreplica answers `FAILED_PRECONDITION` (`details.reason:\n\"read_only_replica\"`), and it names `/admin/keys` and\n`/admin/keys/revoke`. Present since v0.2.0. Mark chose a public fix PR\nover an advisory.\n\n## 🧪 Reproduction\nRED commit 41b2c512, failing on trunk 05e75f2:\n```\ncargo test -p aletheia-server --test warden_replica_read_only\nroutes that did not refuse on a replica:\n/constraints/unique -> 200 {\"label\":\"Person\",\"property\":\"email\",\"success\":true}\n/vector/indexes -> 200 {\"dimensions\":4,...,\"success\":true}\n/namespaces -> 200 {...,\"name\":\"warden-ns\"}\n/admin/keys -> 200 {\"data\":{...,\"role\":\"admin\"},\"success\":true}\n/subjects/designate -> 200 {\"error\":{\"code\":\"FAILED_PRECONDITION\",\"message\":\"encryption is not configured...\"}}\n/subjects/erase -> 200 {\"error\":{\"code\":\"FAILED_PRECONDITION\",\"message\":\"subject 'warden' is not designated...\"}}\n\ncargo test --test replication_role_enforcement\nunique_constraint_ddl_rejected_on_replica: enable must be rejected on a replica: ()\n```\nImpact measured with a live primary→replica stream: the constraint DDL\nwrites a `DeclareUniqueConstraint` record into the **replica's own\nWAL**. It survives a restart, the primary never has it, and in debug\nbuilds the next `promote_to_primary` panics (`set_next_lsn is\nrecovery-only and must run before any append`).\n\n## 🔎 Root cause\n- `crates/aletheia-server/src/security/auth.rs` `Authorized<C>` checked\nonly role against class. The daemon's handlers call typed\n`AletheiaMcpServer` methods and the key store directly, so they skip the\nreplica check that MCP does in `dispatch_tool` (`src/mcp/server.rs`) and\nthe legacy server does in each handler (`src/http/handlers.rs`,\n`src/http/admin.rs`).\n- `src/db/ops.rs` `enable_unique_constraint` /\n`disable_unique_constraint` are the only WAL appends outside\n`write_transaction`, so `reject_if_replica` never ran for them. Graph\nwrites were already refused.\n\n## 🩹 Fix\n- `Authorized<C>` refuses write-class and admin-class markers on a\nreplica, after the 401/403 check\n(`AccessClassMarker::REFUSED_ON_REPLICA`). Every current and future\nwrite route is covered by its class. The new `ReplicaAdminClass` keeps\n`POST /admin/promote` and `GET /admin/keys` open, as on the legacy\nserver.\n- Constraint DDL calls `reject_if_replica`.\n- `AletheiaHttpError::read_only_replica` is now `pub`, so both servers\nrender one body.\n- Docs: replication-guide.md, CHANGELOG [Unreleased] Security.\n\n## ✅ Verification and re-attacks\n- `cargo test -p aletheia-server`: 381 passed, 0 failed.\n- `cargo test --features\nconfig-toml,mcp-server,sharding-rpc,simulation,cypher --lib` plus the\nreplication_*, documentation_validation and module_layout tests: 6714 +\n42 passed.\n- Clippy (CI feature list, `--workspace --all-targets -D warnings`) and\n`cargo fmt --check` are clean. The rest of the root integration suite\nwas not run locally because the sandbox ran out of disk; CI is the first\nfull run.\n- Variant sweep: graph-write routes (`/nodes*`, `/edges*`, `/batch`) and\n`/drift_monitors` already refused. MCP stdio and `/mcp` refuse in\n`dispatch_tool`. The legacy HTTP server is not affected. No other\n`wal.append` outside a transaction (pitr's is a fresh database).\n\n## 📡 Blast radius\nReplica daemons only. A primary is unchanged.\n\n## 📜 Compatibility\nOn a replica, these routes now answer 412 `FAILED_PRECONDITION` instead\nof 200. On the Rust API, constraint DDL on a replica returns\n`TransactionError::ReadOnlyReplica`.\n\nSide finding (not security, not fixed here): after promotion, a unique\nconstraint declared on the primary does not bind for values that arrived\nby replication. An issue draft is waiting for Mark.\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-13T13:24:34-06:00",
          "tree_id": "42c9342ed84f71f2d65d76d526f09f1532ce897a",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/87e4e8ce4aed04f82747453489be9c14cf7ebb06"
        },
        "date": 1797191504644,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 112.84968063475284,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 17.345109907706853,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 133.16155056810908,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 110.20595091006118,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 136.78255810075382,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 321943.65606864955,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}