{
  "lastUpdate": 1797525211751,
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
          "id": "d0a800cdc56ea85307f129847a9a2609a46f966d",
          "message": "🗃️ Ledger: answer the indexed equality from the property scan (instructions -84%, scan rows 2,248→1) (#4066)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RLjSntNfEhH6CA562q75CWR)_\n\n## 🎯 Workload\n\nCurrent-state AQL `WHERE` with more than one equality, written in\nwhatever order the caller thinks of them. Harness:\n`examples/ledger_conjunctive_filter_workload.rs` with the new\n`LEDGER_SET=order`, through `AletheiaDB::execute_aql`. It uses the #4051\nfixture at 1k / 5k / 20k nodes: `Person` 85%, unique `email`, `city`\nskewed over 20 values (30% unset, explicit nulls), `status` 5 values\n(`active` 60%), `verified` bool, `age` Int with a Float every 41st node,\nevery 50th node 60 versions, deletes, retractions, a second namespace,\npower-law edges. Equality indexes on `(Person, email)` and `(Person,\ncity)`. `status` and `verified` are not indexed.\n\n| # | Statement |\n|---|---|\n| o0 | `WHERE n.status = 'pending' AND n.email = e` |\n| o1 | `WHERE n.verified = true AND n.city = c` |\n| o2 | `WHERE n.city = c AND n.email = e` |\n| o3 | `WHERE n.status = 'active' AND n.verified = true AND n.email = e`\n|\n\n## 📈 Profile\n\nThe baseline is in commit 859baff. Callgrind,\n`--toggle-collect='*run_queries*'`, 50 iterations, 352,450,434 Ir at 5k.\nInclusive: `FilterIterator::next` 86.8%, `PropertyScanIterator::next`\n52.3%, `node_ids_by_label_property_scan` 36.2% (the unindexed label\nwalk), `predicate_truth` 22.9%, `CurrentStorage::get_node` 11.4%\n(cloning nodes the filter then drops). The target is the scan running on\nthe wrong equality plus the filtering of its rows, about 87% of the\nworkload.\n\n## 🧭 Plan\n\nBefore (5k):\n```text\n-- o3\nFilter [And([Eq { key: \"verified\", value: Bool(true) }, Eq { key: \"email\", value: String(\"u3@ex.org\") }])]\n  └─ PropertyScan (rows: ~100) [label=Person, key=status]\n```\nAfter:\n```text\n-- o3\nFilter [And([Eq { key: \"verified\", value: Bool(true) }, Eq { key: \"status\", value: String(\"active\") }])]\n  └─ PropertyScan (rows: ~100) [label=Person, key=email]\n```\no0, o1 and o2 move the same way: the scan goes to `email`, `city` and\n`email`. All plans are in `docs/performance/ledger/conjunct-order.md`.\n\n## 💡 Hypothesis\n\n`FilterScanFusion` (#4051) is a logical rule. It sees `Statistics` but\nnot the index registry, so it fuses the **first** equality. When that\nkey has no index, `find_nodes_by_property` compares every node of the\nlabel and the filter throws nearly all of them away. When both keys are\nindexed, it probes the larger bucket.\n\n## 🔧 Change\n\nPhysical planning already holds `CurrentStorage` (it validates vector\nindexes that way). For `Filter(P)` over a fused `PropertyScan`,\n`src/query/planner/index_choice.rs` asks storage how many nodes each\nequality conjunct's index bucket holds. It uses the new\n`CurrentStorage::indexed_property_match_count`, which returns `None`\nwhen no index answers, for example when there is no index or the literal\nis a Float. The scan moves to the smallest bucket, and the old equality\ntakes that conjunct's place in the filter. Ties keep the current scan\nfirst and then the earliest conjunct. The current scan is probed only\nafter another conjunct turns out to be indexed. `FilterScanFusion`\nitself is unchanged. No index was added, and the write path and the lock\norder are untouched.\n\nThe same branch also fixes trunk red: the `module_layout` ratchet asks\nfor `experimental -> db` 56 → 54 after #4062 (separate commit).\n\n## 📊 Measurement\n\n`run_queries` instructions (callgrind):\n\n| Nodes | Before | After | Change |\n|---:|---:|---:|---:|\n| 1,000 | 81,144,340 | 22,426,018 | **-72.4%** |\n| 5,000 | 352,450,434 | 57,298,637 | **-83.7%** |\n| 20,000 | 1,357,659,006 | 186,303,974 | **-86.3%** |\n\nPer statement at 5k (`LEDGER_ONLY`):\n\n| Statement | Before | After | Change |\n|---|---:|---:|---:|\n| o0 | 67,809,704 | 3,376,259 | -95.0% |\n| o1 | 144,599,195 | 46,635,564 | -67.7% |\n| o2 | 12,665,691 | 3,406,490 | -73.1% |\n| o3 | 126,819,836 | 4,313,394 | -96.6% |\n\nNodes the scan returns (`PROFILE` actual rows, before → after). The plan\nshape change holds at all 3 sizes:\n\n| Nodes | o0 | o1 | o2 | o3 |\n|---:|---:|---:|---:|---:|\n| 1,000 | 190 → 1 | 551 → 23 | 23 → 1 | 448 → 1 |\n| 5,000 | 955 → 1 | 2,771 → 109 | 109 → 1 | 2,248 → 1 |\n| 20,000 | 3,816 → 1 | 11,090 → 445 | 445 → 1 | 9,002 → 1 |\n\nBefore the change, o0, o1 and o3 also compared every `Person` (831 /\n4,157 / 16,636). After it, they do a single index probe.\n\nControl: the #4051 `and` set, where the first equality is already the\nbest, at 5k over 3 runs each. Before: 179.9M / 180.0M / 182.2M. After:\n178.0M / 178.8M / 180.7M. The ranges overlap, so the control shows no\nchange.\n\n## ✅ Equivalence\n\n- `LEDGER_MODE=verify`: 544 statements against a Rust oracle\n(three-valued `AND` over every live `Person`), 67,125 oracle rows, 0\nmismatches before and after.\n- `LEDGER_MODE=dump`: the digests are **identical** before and after. At\n1k it is `f1da039ec9b9146d` and at 5k `183776a251ef3072`, over 5,760\nstatements each: 36 statements × 40 probes × {unscoped, `agent_a`, all\nnamespaces, Cypher}. Rows are sorted, except that `ORDER BY` +\ntiebreaker + `LIMIT` rows are compared in order.\n- The new edge cases: an indexed equality that matches nothing behind an\nunindexed one, `= null` on an indexed key, two equalities on one indexed\nkey, a Float literal next to an indexed equality, three equalities,\n`NOT`, an unindexed label, and `ORDER BY`/`LIMIT` behind a re-picked\nscan.\n- The #4051 cases also stay in: nulls, missing keys, Int/Float equality,\ndeleted and retracted nodes.\n- Differential proptest\n`index_choice::tests::differential::reselected_scan_equals_the_unfused_filter`.\nEach case builds random nodes (absent, null, Int, Float, string and bool\nvalues on three keys, plus deletes), turns on indexes for any subset of\nthe keys, and writes 2–4 conjuncts that are mostly equalities. The `AND`\nform must equal its De Morgan form, which never fuses. 5,000 cases were\nclean locally, and the #4051 proptest also passed 5,000.\n- Temporal: `FilterScanFusion` still declines plans that pin a time, so\n`AS OF` / `BETWEEN` never reach this code. Scoping: the namespace filter\nruns above the scan as before, and the dump covers 3 scopes.\n- Unit tests pin the choice rules. Two planner tests were RED on trunk\n(commit 9693a19).\n\n## 💸 Write cost\n\nNone. No index was added and no write-path code changed. Planning adds\none index-bucket length read per indexed equality conjunct of a fused\n`WHERE`: a `DashMap` get, with the planner holding no other lock.\n\n## Gate\n\n- `cargo +1.100.1 clippy --workspace --all-targets` with the CI\n`CLIPPY_FEATURES` plus `cypher`, `-D warnings`: clean.\n- `cargo fmt --all -- --check`: clean.\n- `cargo test --no-fail-fast --features\nconfig-toml,mcp-server,sharding-rpc,simulation,cypher`: all pass except\n2 I/O fault-injection tests\n(`havoc_flush_deadlock::test_flush_deadlock_on_io_error`,\n`regression_flush_corruption`). Those two fail only because the sandbox\nruns as root, and they fail on trunk too.\n\n## 🔬 Reproduce\n\n```text\ncargo build --profile bench --features cypher --example ledger_conjunctive_filter_workload\nB=target/release/examples/ledger_conjunctive_filter_workload\nLEDGER_MODE=verify $B\nLEDGER_MODE=explain LEDGER_NODES=5000 $B\nLEDGER_MODE=dump LEDGER_NODES=1000 $B\nLEDGER_SET=order valgrind --tool=callgrind --toggle-collect='*run_queries*' $B\nLEDGER_SET=order LEDGER_ONLY=3 valgrind --tool=callgrind --toggle-collect='*run_queries*' $B\n```\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-17T10:14:35-06:00",
          "tree_id": "3c4d761d5e1f275e0359b40a1d58ee0906f1ce94",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/d0a800cdc56ea85307f129847a9a2609a46f966d"
        },
        "date": 1797525211750,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 155.1049644817428,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 17.35033473979463,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 158.7332475580464,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 139.32262478578747,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 160.58049733517018,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 344226.70831973,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}