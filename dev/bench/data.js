{
  "lastUpdate": 1798511782423,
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
          "id": "19ed50cad2c32009aa03a9ea6c74812e7b8974be",
          "message": "📖 Folio: make the vector search guides compile (broken example lines 54 → 0) (#4259)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5R4RLoaPVAQ83sSX9KXp29Bf)_\n\nThe Rust examples in the three vector search guides now compile, and two\nnew tests stop living docs from teaching APIs that do not exist.\n\n## 🎯 Question\n\n\"How do I tune the vector index, search a named property, or read a\nvector error?\" The source is a drift-scan hit, not a user report: I\nfound no issue about it. The answers are in\n`vector-search-performance.md`, `vector-search-troubleshooting.md` and\n`vector-search-integration.md`.\n\n## 🔍 Class: accuracy\n\nThe guides exist and are easy to find, but the code in them does not\ncompile:\n\n- `with_connectivity`, `with_expansion_add` and `with_expansion_search`\nare not on `HnswConfig`. The methods are `with_m`,\n`with_ef_construction` and `with_ef_search`.\n- `find_similar_by_embedding_in`,\n`find_similar_by_embedding_in_with_label` and `rank_by_similarity_in`\nare not on `AletheiaDB`.\n- `AletheiaDB::new()` returns a `Result`. 20 examples in 9 docs used it,\nor `with_unified_config`, as the database, including the first Quick\nStart block of the integration guide.\n- The troubleshooting guide listed error names that the code never\nprints (`VectorIndexNotEnabled`, `VectorIndexAlreadyEnabled`).\n- Three benchmark filters in the performance guide matched no benchmark,\nso the command ran nothing.\n\n## 📈 Evidence\n\n- I compiled every Rust block of the three guides, each as its own\nfunction with stub inputs. 85 blocks compiled, 7 skipped (signature\nlists, external crates): **54 error lines**.\n- Name scan of all living docs at trunk `423847c`: **104** distinct\nunknown API names. The vector guides are the largest group by broken\nlines. The persistence guide (19 names) and the sharding guide (17) are\nnext.\n- `just` recipes, relative links, env vars, feature flags and `cargo\nxtask` lanes in docs had no real drift.\n- Retrieval: a search for the HNSW settings lands on the performance\nguide at once. It dead-ends when the reader compiles the first example.\n\n## 🔧 Change\n\nFix in place. No page is added, moved or deleted, and deletion does not\nfit because the pages answer live questions.\n\n- The three guides use the real API. Error headings show the text that\nthe code prints, copied from a run.\n- The troubleshooting guide now says that `enable_vector_index` does not\nindex existing nodes, and points to `rebuild_vector_index`. This gives\nempty results, and the guide did not mention it.\n- The score ranges are corrected: cosine is -1 to 1, and Euclidean is\nthe negative squared distance.\n- Wrong names are fixed in the contradiction genealogy, half-life and\nMCP server examples, and in `VECTOR_SEARCH_DESIGN.md`. The only file\nunder `src/` is a doc comment in `src/mcp.rs`.\n- `tests/documentation_validation.rs` has two new rules.\n`living_docs_rust_examples_name_existing_apis` has a budget per doc\n(`UNKNOWN_API_BUDGET`) that only goes down.\n`living_docs_rust_examples_handle_the_constructor_result` has no budget.\n\nTrunk (#4258) rewrote the tiered storage guide and fixed the four names\nin `PERSISTENCE.md`, so this PR keeps trunk's text for both.\n\n## 📊 Measurement\n\n| | Before | After |\n|---|---|---|\n| Error lines, three vector guides, compiled | 54 | 0 |\n| Constructor calls that skip the `Result` | 20 | 0 |\n| Unknown API names in living docs | 104 | 88 |\n| Pages | same | same |\n\nThe name test cannot see a wrong argument or a method on the wrong type,\nexcept on `db`. The compile check covers those, but it is a script that\nI ran, not a CI step. The 88 names left are recorded in the budget. The\npersistence guide is the next target.\n\n## 🔬 Reproduce\n\n```bash\ncargo test --test documentation_validation   # fails at the first commit, passes at the second\n```\n\nChecks run here: `cargo fmt --all -- --check`, and clippy with the CI\nfeature set (`cargo clippy --workspace --all-targets --features\naletheiadb/config-toml,aletheiadb/mcp-server,aletheiadb/sharding-rpc,aletheiadb/simulation\n-- -D warnings`), both clean. In the test suite, 8,866 tests passed\nbefore my time limit. Two failed, `havoc_flush_deadlock` and\n`regression_flush_corruption`; earlier runs record both as failing only\nfor the root user of this sandbox. CI runs the full suite.\n\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-28T19:49:09-06:00",
          "tree_id": "9b94e4a5576d6893027fbe2d846c5f45a64c2c2a",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/19ed50cad2c32009aa03a9ea6c74812e7b8974be"
        },
        "date": 1798511782423,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 302678.8014775241,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 17.256376279750032,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 116.40714422954883,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 110.35043117933992,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 117.24076798720705,
            "unit": "ns"
          },
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 108.92583104776688,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}