{
  "lastUpdate": 1796746283114,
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
          "id": "47e418c105b9ed7e91797d1782a8d7e735513e25",
          "message": "⚡ Bolt: resolve FilterIterator WHERE keys once per query (instructions -13.0%) (#3976)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RLr1kogh466aZMKnaDHqokb)_\n\n## 🎯 Workload\n\n`examples/bolt_aql_workload.rs`: the `execute_aql` string-in path\n(parse, `QueryPlanner::plan`, `QueryExecutor::execute`), as the MCP\n`query` tool uses it. 2,000 `Person` nodes, 12,000 `KNOWS` edges, then\n1,000 queries of\n`MATCH (n:Person)-[:KNOWS]->(f:Person) WHERE n.age = {age} RETURN\nf.name, f.age ORDER BY f.age DESC LIMIT 10`.\nThis path had no Bolt profile before.\n\n## 📈 Profile (callgrind, baseline, inclusive Ir)\n\n| Function | Share of Ir |\n|---|---:|\n| `FilterIterator::next` | 94.6% |\n| `TraversalIterator::next` | 61.6% |\n| `FilterIterator::property_leaf_truth` | 20.7% |\n| `PropertyMap::get` | 18.05% |\n| **`StringInterner::get_id`'s `DashMap<Arc<str>, InternedString>`\nlookup** (target) | **17.53%** |\n| `CurrentStorage::get_node` | 8.0% |\n| `drop_glue::<QueryRow>` | 6.6% |\n\nTop self cost: `memcpy` 7.1%, `TraversalIterator::next` 6.1%, SipHash\n`write` 4.6%, `_int_free` 4.3%, `_int_malloc` 3.1%.\n\n## 💡 Hypothesis\n\n`PropertyMap::get(&str)` turns the key into an interned id through the\nglobal interner on **every row**: a SipHash of the key, a DashMap shard\nread lock, and a probe. That is about 320 instructions per row for a\n3-byte key. A filter's predicate has a handful of fixed keys, so they\ncan be resolved once when the `FilterIterator` is built.\n\n## 🔧 Change\n\n- `ResolvedKeys` (`src/query/executor/iterators.rs`): at construction,\nwalk the predicate tree (all keyed leaves, through\n`And`/`Or`/`Not`/`EdgeScoped`), and keep up to 8 distinct `(key,\nInternedString)` pairs. `property_leaf_truth` looks them up with a short\nstring compare and then `get_by_interned_key`.\n- A key the interner does not know at construction is not cached and\nfalls back to `PropertyMap::get`, so a key interned by a concurrent\nwrite later still matches. An interned id never changes for its string,\nso a cached entry stays valid. Past 8 keys, the remaining keys fall back\ntoo.\n- No public API change, no lock-order change, no `unsafe`, no new\ndependency. No existing test changed.\n- 3 new unit tests in `src/query/executor/iterators/tests.rs`:\nlate-interned key fallback, key collection and dedup through\ncombinators, and the 8-key cap fallback.\n\n## 📊 Measurement (callgrind `Ir`, same machine, same session)\n\n| | Baseline (`37a0dfa`) | After | Delta |\n|---|---:|---:|---:|\n| Total Ir | 22,079,843,691 | 19,207,882,992 | **-13.0%** |\n| Query phase (total minus `BOLT_QUERY_ITERS=0` setup, 427,772,159) |\n21,652,071,532 | 18,780,110,833 | **-13.3%** |\n| `property_leaf_truth` inclusive | 4,573,512,000 | 1,693,176,000 |\n-63.0% |\n| Interner `DashMap` lookup inclusive | 3,870,047,216 | 749,180,754 |\n-80.6% |\n\nThe remaining interner lookups come from `ProjectIterator` and\n`SortIterator`, which run only on rows that pass the filter. Output is\nthe same (`sink=10000`).\n\n## 🔬 Reproduce\n\n```text\ncargo build --profile bench --example bolt_aql_workload\nBOLT_QUERY_ITERS=1000 valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \\\n    target/release/examples/bolt_aql_workload\ncallgrind_annotate --inclusive=yes /tmp/cg.out | head -60\n```\n\nRun it at `37a0dfa` (baseline commit; numbers recorded in the example\nheader) and at this PR's head.\n\n## Gates\n\n- `cargo +1.100.1 fmt --all -- --check`: clean.\n- `cargo +1.100.1 clippy --workspace --all-targets --features\n\"aletheiadb/config-toml,aletheiadb/mcp-server,aletheiadb/sharding-rpc,aletheiadb/simulation\"\n-- -D warnings` (CI's lint command): clean. `--all-features` could not\nbuild here because `ort-sys` cannot download ONNX Runtime in this\nsandbox.\n- `cargo test --no-fail-fast --features\n\"config-toml,mcp-server,sharding-rpc,simulation,cypher\"`: lib 6,464\npassed; 263 test binaries pass. Two fail in this sandbox only, and are\nnot related to the query executor:\n`regression_flush_corruption::test_metadata_corruption_on_error` and\n`havoc::...::test_flush_deadlock_on_io_error` inject I/O errors with\nfile permissions, which do not apply when tests run as root.\n\n## Also noticed (not in this PR)\n\n1. The `MATCH (n)-[]->(f) WHERE n.age = ...` filter is applied to the\nrow entity after the hop, so it tests `f.age`, not `n.age`\n(`EdgeScope::scope_leaf` leaves anchor-variable leaves unscoped \"to\npreserve prior behavior\"). Pushing the anchor predicate below the\ntraversal would make it correct and remove most of the 61.6% traversal\ncost, but that changes results, so it needs a human decision. Verified\nwith a two-node repro and filed as #3977.\n2. Trunk's Docker build (`Build, smoke-test and scan image`) fails on\n`5db0b74`: #3930 bumped `redb` to 5.0.1 in `Cargo.lock` only, while\n`Cargo.toml` still says `redb = \"4.1\"`, so `cargo build --locked`\nrefuses the lock file.\n\nhttps://claude.ai/code/session_014SDXs4Pp3eZhSEhd31PG85\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-08T10:00:25-06:00",
          "tree_id": "ca8690fa142ce909d8fd71b85d4a564398aff494",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/47e418c105b9ed7e91797d1782a8d7e735513e25"
        },
        "date": 1796746283114,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 128.3839105410984,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 12.984956674031519,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 171.7062887627643,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 146.84945217586966,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 199.21497704410496,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 269158.5012220411,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}