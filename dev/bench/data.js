{
  "lastUpdate": 1797294831310,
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
          "id": "fbafa1bac944fdfd7df5d9a2180a8e49002943fa",
          "message": "🗃️ Ledger: fuse an AND's equality conjunct into the property scan (instructions -68%, scan rows 4,157→1) (#4051)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RRMYPt3e1FtEHrCpRL4ZcuF)_\n\n## 🎯 Workload\n\nCurrent-state AQL `WHERE` that pairs an equality with another condition,\nthe way an LLM caller narrows a lookup: `MATCH (n:Person) WHERE n.email\n= 'u7@ex.org' AND n.verified = true RETURN n.name`. Harness:\n`examples/ledger_conjunctive_filter_workload.rs`, through\n`AletheiaDB::execute_aql`.\n\nFixture (1k / 5k / 20k nodes): `Person` 85%, `Company` 10%, `Doc` 5%;\nunique `email`/`name`; `city` skewed over 20 values, 30% never set,\nevery 13th node later stores an explicit `null`; `status` 5 values with\n`active` at 60%; `age` an int, a `Float` on every 41st node; every 50th\nnode has 60 versions, the rest 1 to 8; every 97th deleted, every 89th\nretracted; every 11th in namespace `agent_a`; power-law `KNOWS` edges.\nEquality indexes on `(Person, email)` and `(Person, city)`; `status` is\nunindexed.\n\n| # | Statement |\n|---|---|\n| s0 | `WHERE n.city = '<c>' AND n.age > 40` |\n| s1 | `WHERE n.email = 'u<p>@ex.org' AND n.verified = true` |\n| s2 | `WHERE n.age >= <a> AND n.status = 'pending'` |\n| s3 | `WHERE n.email = 'u<p>@ex.org'` (control) |\n\n## 📈 Profile (baseline, trunk `23fbd32`, 5,000 nodes, 50 iterations)\n\ncallgrind `--toggle-collect='*run_queries*'`: **572,642,588 Ir**. s0\n32.4%, s1 25.8%, s2 41.5%, s3 0.4%: the three conjunctive statements are\n**99.6%** of the workload. s1 returns the same node as s3 but costs\n**65×** as much (2.96M vs 45K Ir per call). Inclusive:\n`FilterIterator::next` 82.1%, `predicate_truth` 34.8%,\n`NodeScanIterator::next` 33.2% (node clones), `memcpy` 8.7% self.\n\n## 🧭 Plan\n\nBefore (all three conjunctive statements, at 1k, 5k and 20k):\n```text\nFilter [And([Eq { key: \"email\", .. }, Eq { key: \"verified\", value: Bool(true) }])]\n  └─ NodeScan (rows: ~1000) [label=Person]\n```\nAfter:\n```text\nFilter [Eq { key: \"verified\", value: Bool(true) }]\n  └─ PropertyScan (rows: ~100) [label=Person, key=email]\n```\n\n## 💡 Hypothesis\n\n`FilterScanFusion` turns `Filter(Eq)` over a labeled `NodeScan` into a\n`PropertyScan` (index probe, or an in-place label scan without cloning).\nIt only matches a **bare** `Eq`. The converter folds `a AND b` into one\n`Filter(And([..]))`, so adding any second condition drops the plan to\n\"clone every node of the label into a row, then filter\", and the\nequality index goes unused.\n\n## 🔧 Change\n\n`FilterScanFusion` also matches `Filter(And([..]))` over a labeled\n`NodeScan`. The first conjunct that is an `Eq` on a real property (not a\n`_` pseudo-key) becomes the `PropertyScan`; the other conjuncts stay, in\ntheir original order, in a `Filter` above it. A one-conjunct `And`\nbecomes a bare `PropertyScan`. Plans whose temporal context pins a time\n(`AS OF`, `BETWEEN`) are still left alone. No index added, no write-path\nchange, no lock touched.\n\n## 📊 Measurement\n\ncallgrind Ir in `run_queries` (deterministic counter), 50 iterations:\n\n| Nodes | Before | After | Change |\n|---:|---:|---:|---:|\n| 1,000 | 123,490,299 | 44,534,283 | **-63.9%** |\n| 5,000 | 572,642,588 | 181,399,847 | **-68.3%** |\n| 20,000 | 2,288,693,382 | 681,565,347 | **-70.2%** |\n\nPer statement at 5,000 nodes (`LEDGER_ONLY=n`):\n\n| Statement | Before | After | Change |\n|---|---:|---:|---:|\n| s0 `city = c AND age > 40` | 185,377,954 | 36,587,939 | -80.3% |\n| s1 `email = e AND verified = true` | 147,819,900 | 3,144,466 | -97.9%\n|\n| s2 `age >= a AND status = 'pending'` (unindexed) | 237,367,748 |\n136,743,907 | -42.4% |\n| s3 `email = e` (control) | 2,262,403 | 2,262,517 | 0.0% |\n\nNodes materialized by the scan (`PROFILE` actual rows), plan-shape\nchange at three sizes:\n\n| Nodes | s0 | s1 | s2 |\n|---:|---:|---:|---:|\n| 1,000 | 831 → 23 | 831 → 1 | 831 → 190 |\n| 5,000 | 4,157 → 109 | 4,157 → 1 | 4,157 → 955 |\n| 20,000 | 16,636 → 445 | 16,636 → 1 | 16,636 → 3,816 |\n\nClears the floor several ways: ≥20% instructions on queries that are\n99.6% of the workload, ≥50% fewer entities visited, a full label scan\neliminated on s0/s1, and a plan-shape change shown at 3 sizes. WAL\nbytes, fsyncs, allocations on the write path and lock holds: unchanged\n(planner-only change).\n\n## ✅ Equivalence\n\n- **`verify`**: every workload statement vs an independent Rust oracle\n(all live `Person` nodes, three-valued `AND`): 272 statements, 50,738\nrows, **0 mismatches** before and after.\n- **`dump` digests identical** before and after: 1k `55bca91555912de7`,\n5k `fe4d5158e0965881`. Each is 3,840 statements (24 statements × 40\nprobes × {unscoped AQL, `agent_a` scope, all namespaces, Cypher}), full\nsorted rows with version and every property. Covers a stored `null`, `=\nnull`, `IS NULL`/`IS NOT NULL`, a missing key, `Float` and `Int`/`Float`\nequality, two equalities on one key, an equality matching nothing,\n`NOT`, `OR`, an unknown label, deleted and retracted nodes, and `ORDER\nBY` with a tiebreaker plus `LIMIT` (compared in order). The 120 errors\nare the same statements before and after.\n- **Differential proptest**\n`filter_scan_fusion::tests::differential::fused_and_equals_unfused_filter`:\nrandom nodes with absent / null / `Int` / `Float` / string / bool values\non three keys, deletes, index on or off, one or two extra conjuncts,\nequality first or last. `WHERE a AND b` (fused) must equal `WHERE NOT\n(NOT (a) OR NOT (b))` (never fused; the same predicate under Kleene\nlogic) and must not error. 4,000 cases clean locally (CI runs 96).\n- **Scoping**: namespace scope is applied by the executor over whatever\nthe scan yields; the dump compares three scopes. **Temporal**:\npinned-time plans are excluded by the existing `pins_time` guard, tested\nfor the `And` form too.\n- Existing tests unchanged and green: `cargo test --lib` with the CI\nfeatures + `cypher` (6,774 passed, includes the Cypher compat suite), 41\nquery / Cypher / index / docs integration test files, the rule's\ndoctest.\n\n## 💸 Write cost\n\nNone. No index added; the change is a logical-plan rewrite.\n\n## Commits\n\n1. `perf(ledger): conjunctive WHERE harness and baseline` (harness +\n`docs/performance/ledger/conjunctive-filter.md` baseline)\n2. `test(planner): …` RED (three rule tests fail on trunk; the\ndifferential passes on trunk)\n3. `perf(planner): fuse an AND's equality conjunct into PropertyScan`\nGREEN + after numbers + CHANGELOG\n\nKnown limit: the rule picks the *first* equality, without knowing which\none is indexed (the logical rules don't see the index registry). `WHERE\nn.status = 'active' AND n.email = 'x'` fuses on `status` (still much\ncheaper than before, but not the index probe). Choosing the indexed\nconjunct is a follow-up.\n\n## 🔬 Reproduce\n\n```text\ncargo build --profile bench --features cypher --example ledger_conjunctive_filter_workload\nB=target/release/examples/ledger_conjunctive_filter_workload\nLEDGER_MODE=verify $B\nLEDGER_MODE=explain LEDGER_NODES=5000 $B\nLEDGER_MODE=dump LEDGER_NODES=1000 $B\nvalgrind --tool=callgrind --toggle-collect='*run_queries*' $B\nLEDGER_ONLY=1 valgrind --tool=callgrind --toggle-collect='*run_queries*' $B\nPROPTEST_CASES=4000 cargo test --lib fused_and_equals_unfused_filter\n```\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-14T18:20:27-06:00",
          "tree_id": "48c48a6efe1dfab31397fe54615a272b11f4e28e",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/fbafa1bac944fdfd7df5d9a2180a8e49002943fa"
        },
        "date": 1797294831309,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 155.22528029140653,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 17.456853634088013,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 159.73092180828976,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 140.50001105117335,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 160.86501324257316,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 359331.237353596,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}