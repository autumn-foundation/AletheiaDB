{
  "lastUpdate": 1797009658859,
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
          "id": "55507f1fe7ef4bc48891a3be32b2c0e4dc951aba",
          "message": "🛡 Warden: enforce tenant quotas at commit so the tenant MCP server cannot exceed them (quota bypass, multi-tenancy) (#4013)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RKs8HqWSV8NRAmaj72M3JZX)_\n\n🎯 **Surface**: multi-tenancy (`src/tenant.rs`, Issue #3365): the\ntenant-scoped MCP server `TenantHandle::mcp_server()` and writes through\n`TenantHandle::db()`.\n\n🕵️ **Threat model**: someone who controls the agent (or prompt) driving\none tenant's MCP server can create nodes and edges past that tenant's\nquota, without limit, through the server's `create_node`, `create_edge`\nand `apply_batch` tools. The operator did nothing the guide told them\nnot to do: the guide presents `mcp_server()` as the tenant-scoped\nsurface and says over-quota writes are refused. On a shared host, that\none tenant can then fill the memory and disk the other tenants use.\n\n🧪 **Reproduction**: `tests/warden_tenant_quota.rs`, committed first in\nits own commit (cb446b02). Results on trunk `18cd506`:\n\n```\nmcp_create_node_cannot_exceed_tenant_node_quota   max_nodes=2, 5 create_node calls   -> left: 5   right: 2\nmcp_create_edge_cannot_exceed_tenant_edge_quota   max_edges=1, 4 create_edge calls   -> left: 4   right: 1\nmcp_apply_batch_cannot_exceed_tenant_node_quota   max_nodes=3, 50-op apply_batch      -> left: 50  right: 0\ndb_handle_write_cannot_exceed_tenant_node_quota   max_nodes=2, 5 db().create_node     -> left: 5   right: 2\nmcp_delete_frees_tenant_quota                     2nd create over max_nodes=1 succeeded\n```\n\n🔎 **Root cause**: only `TenantHandle::create_*` checked the quota, by\nreserving through `Tenant::reserve_node` / `reserve_edge` before calling\nthe database (`src/tenant.rs`). Nothing below the handle knew the quota\nexisted, and `mcp_server()` is just\n`AletheiaMcpServer::new(Arc::clone(self.db()))`.\n\n🩹 **Fix**: the quota is now enforced where every write ends up, at\ncommit.\n- New `src/core/write_admission.rs` adds `WriteAdmission`,\n`AdmissionTicket` and `WriteDelta`.\n- `AletheiaDB` gets `write_admission: OnceLock<Arc<dyn\nWriteAdmission>>`, and every `WriteTransaction` carries it.\n- `commit_with_timestamp_inner` counts the buffered ops (creates,\ndeletes, retracts, updates) and takes a ticket after the constraint\ncheck and before the timestamp lock and WAL append. It commits the\nticket next to the constraint guard. If the commit fails, the ticket is\ndropped and its reservation is released.\n- The quota and the exact counters move into a `TenantLedger`, which\neach tenant database carries as its admission. The handle, `db()`, the\nMCP server, import, CAS and cascade deletes therefore all share one\nledger. A commit reserves only its net growth, so a delete-plus-create\nat the cap still fits. A commit that only deletes skips the byte checks,\nso a tenant that is full can still free space.\n- A database outside a `TenantManager` has no admission: its commits pay\none `OnceLock::get` and skip the step.\n- Docs: the `src/tenant.rs` module docs, the `TenantHandle::db` and\n`mcp_server` docs, `docs/guides/multi-tenancy.md`, and a CHANGELOG\n[Unreleased] Security entry.\n\n✅ **Verification and re-attacks**\n- The new test file passes: 5/5.\n- `tests/multi_tenant_isolation.rs` passes: 6/6, including the\nconcurrent soak test with 0 quota-bypass writes.\n- The `tenant::` unit tests pass: 30.\n- Full `cargo test --features\nconfig-toml,mcp-server,sharding-rpc,simulation,cypher` is green except\n`havoc_flush_deadlock` and `regression_flush_corruption`. Both fail only\nbecause the sandbox runs as root, and they fail on trunk too.\n- `cargo test -p aletheia-server` is green.\n- `cargo clippy --workspace --all-targets` with the CI feature set plus\n`cypher,sql,nova,testing` passes with `-D warnings`. `--all-features`\ncannot build here because the `ort-sys` download is blocked.\n- `cargo check --no-default-features` is clean.\n\nVariant sweep: every entity write goes through `WriteTransaction`\ncommit. I checked import (`src/api/import.rs`), CAS, cascade delete,\nretract and `apply_batch`. Restore and replica apply skip commit;\nrestore reseeds the counters.\n\nOne existing test changed:\n`tenant::tests::counter_never_underflows_on_bypass_delete` asserted the\nbypass itself (`db()` writes left unaccounted). It now asserts that\n`db()` writes are counted and that a delete through the handle balances\nthem, and it is renamed `counter_never_underflows_on_db_handle_delete`.\nI also added unit tests for net growth, for releasing the reservation\nwhen a ticket is dropped, and for releasing the node reservation when\nthe edge quota refuses the write.\n\n📡 **Blast radius**: affects v0.2.0 to v0.4.0, but only for embedders\nthat run `TenantManager` with quotas and give agents the tenant MCP\nserver. Impact is availability and accounting only. Mark chose a public\nfix PR over a private advisory.\n\n📜 **Compatibility**: a write through `TenantHandle::db()` that passes\nthe quota now fails with `RESOURCE_EXHAUSTED`\n(`TenantError::QuotaExceeded`, same envelope as before). `usage()` now\ncounts every committed write. There is no on-disk format change and no\nchange to response shapes.\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-11T11:02:27-06:00",
          "tree_id": "d9588320ce78192998a2ff61d73fafa19979713b",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/55507f1fe7ef4bc48891a3be32b2c0e4dc951aba"
        },
        "date": 1797009658858,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 153.66068968550405,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 26.808101123637044,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 171.01110183539046,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 152.59047121284294,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 169.3401210787775,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 467187.09562623303,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}