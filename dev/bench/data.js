{
  "lastUpdate": 1797524742480,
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
          "id": "a4409bcc933920196d4ec6c9391591c9db62e3d2",
          "message": "⚡ Bolt: build the default namespace and scan reserved keys without allocating (allocs -13.0%) (#4067)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RTL9W8Q1k86XyiCEzHzuBYY)_\n\n## 🎯 Workload\n\n`examples/bolt_durable_write_workload.rs` at its defaults: an ingest\nsession against `AletheiaDB::open(dir)` (WAL + index persistence, group\ncommit). 150 transactions of 20 node creates, edges between them, then 3\nrounds of property updates on every node, then close (index\npersistence). Every entity is in the `default` namespace, which is what\nany caller that never names a namespace gets.\n\n## 📈 Profile (trunk `b7a0df6`)\n\ncallgrind: 418.3M Ir, flat. malloc/free family about 30% of self cost,\nthen SipHash 2.6%, memcpy 3.5%. Inclusive: `commit_with_timestamp_inner`\n53%, `apply_node_update` 18.9%, background index persistence at close\n20.3%.\n\nDHAT: 390,758 blocks, 99.5 MB. Top sites by block count:\n\n| Blocks | Share | Site |\n|---:|---:|---|\n| 66,265 | 17.0% | hashbrown table allocs (property maps, many callers)\n|\n| **29,700** | **7.6%** | `Namespace::default()` `to_string`\n(`namespace.rs:207`), via `namespace_of` from `restamp_namespace`,\n`CurrentIndexes::insert_node`, and the write closures |\n| 21,000 | 5.4% | `Arc<PropertyMap>` per stored version |\n| **20,850** | **5.3%** | `first_reserved_key` copies **every** key into\na `String` before testing its prefix (`namespace.rs:698`) |\n| 18,200 | 4.7% | `StringInterner::get_all_strings` (persistence at\nclose) |\n\nThe two namespace sites are **50,550 blocks, 12.9% of all allocations**.\nIn instructions they are small (about 1.8%), so this PR is claimed on\nthe allocation floor, not the instruction floor.\n\n## 💡 Hypothesis\n\n1. `Namespace` holds a `String`, so the default namespace is a fresh\nheap copy of `\"default\"` every time an unstamped entity's namespace is\nresolved. Borrowing the `&'static str` removes one allocation per\nresolve.\n2. `first_reserved_key` runs on every user write\n(`reject_reserved_keys`) and on every `Node`/`Edge::user_properties`\nread. It allocates one `String` per property key and almost never finds\na reserved one. Testing the prefix inside `resolve_with` and copying\nonly a hit removes one allocation per key.\n\n## 🔧 Change\n\n- `Namespace(String)` becomes `Namespace(Cow<'static, str>)` (the field\nis private; no public signature changes). `Default` and the fail-closed\n`unresolved()` sentinel borrow their static names. `into_string` uses\n`into_owned`. `Eq`/`Hash`/`Ord` on `Cow<str>` behave like they do on\n`String`.\n- `first_reserved_key` uses `find_map` with\n`is_reserved_property_key(s).then(|| s.to_string())`. It returns the\nsame key as before.\n- `tests/namespace_alloc.rs` (new): a counting allocator, local to that\ntest binary, asserts that `Namespace::default()`, `Node::namespace()`,\n`Edge::namespace()` and `Node::user_properties()` (no reserved key)\nallocate 0 times, plus a guard that a reserved key is still elided and\nstill resolves its namespace. Commit 1 has these RED (1, 1, 1 and 4\nallocations).\n- `tests/module_layout.rs`: an earlier commit lowered the trunk ratchet.\nTrunk has since lowered it further (to 52), and the merge takes trunk's\nvalue, so the net diff no longer touches this file.\n\n## 📊 Measurement\n\nSame machine, same session. Baseline is commit 1 (`65f54f2`, trunk\ncode), after is commit 2.\n\n| Counter (tool) | Before | After | Delta |\n|---|---:|---:|---:|\n| Heap blocks (DHAT) | 390,758 | 340,118 | **−12.96%** |\n| Heap bytes (DHAT) | 99,483,340 | 99,153,081 | −0.33% |\n| Instructions, median of 3 (callgrind) | 418,262,135 | 410,838,892 |\n−1.77% |\n\nCallgrind spread between the 3 runs: 0.03% before and 0.06% after.\n\n## 🔬 Reproduce\n\n```bash\ncargo build --profile bench --example bolt_durable_write_workload\nvalgrind --tool=dhat --dhat-out-file=/tmp/dhat.out target/release/examples/bolt_durable_write_workload\nvalgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out target/release/examples/bolt_durable_write_workload\ncargo test --test namespace_alloc\n```\n\n## Checks\n\n- `cargo +1.100.1 clippy --workspace --all-targets --features\n<CLIPPY_FEATURES>,aletheiadb/cypher -- -D warnings`: clean.\n- `cargo fmt --all`: clean.\n- `cargo test --no-fail-fast --features\nconfig-toml,mcp-server,sharding-rpc,simulation,cypher`: everything\npasses except two I/O fault-injection tests\n(`havoc_flush_deadlock::test_flush_deadlock_on_io_error`,\n`regression_flush_corruption::test_metadata_corruption_on_error`). Those\nfail only when run as root in the sandbox, and fail the same way on\ntrunk. `module_layout` passes after merging trunk.\n\nhttps://claude.ai/code/session_014SDXs3kF5wZ6xxL1bgLP6N\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-17T10:11:57-06:00",
          "tree_id": "742e4543b42fe79f7ac7a76dd900c7123ee0c8e3",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/a4409bcc933920196d4ec6c9391591c9db62e3d2"
        },
        "date": 1797524742479,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 156.3528521036761,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 27.101016625556667,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 167.46425807512242,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 149.42022817799966,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 163.21824121982226,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 461194.5790242697,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}