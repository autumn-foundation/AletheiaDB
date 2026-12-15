{
  "lastUpdate": 1797350843480,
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
          "id": "4e4a13d3c5b7ea74604fd347b16f0df60a9ea3dd",
          "message": "🌟 Nova: Corroboration Audit (is this agreement really independent?) (#4064)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RAGvvpPc6Dd5ZXbm2Bv2C1X)_\n\n## 💡 The Spark\n\nTrust propagation's noisy-OR is the \"corroboration\" combinator: more\nsupporting facts raise confidence. The trust guide admits the catch: a\nshared ancestor counts once **per premise** that reads it, so\n`noisy_or{b = 0.6, c = 0.6}` from one shared `r = 0.6` gives `0.84`.\n\nThat diamond is how LLM memory usually looks. An agent reads one press\nrelease, writes a summary, an entity extraction and a quote card from\nit, then concludes from the three. Computed confidence reports `1 - 0.4³\n= 0.936`, three confirmations, for what is **one 0.6 source**. Nothing\nin the API could tell anyone that the agreement was an echo.\n\n## 🛠️ The Feature\n\n`src/experimental/reasoning/corroboration.rs`, behind\n`semantic-reasoning`:\n\n```rust\n// One fact: is the agreement behind it independent?\nlet c = db.corroboration(EntityId::Node(conclusion))?.unwrap();\nc.computed;               // 0.936, as computed_confidence reports it\nc.adjusted;               // 0.6, each evidence group counted once\nc.inflation;              // 0.336\nc.independent_lines();    // 1\nc.groups[0].shared_evidence; // [press_release], the source the \"agreement\" rests on\n\n// The whole store: every echo, largest inflation first.\nlet audit = db.corroboration_audit(&CorroborationQuery::new().with_min_inflation(0.05))?;\n```\n\n**Rule.** A premise's *evidence* is the premise plus every fact the\ntrust evaluator reads to compute it. The walk is head-following, the\nsame graph `trust_dependents` walks in reverse (ADR-0076), so a\ncorrected premise is read through its new justification. Premises whose\nevidence intersects fall into one *evidence group* (connected\ncomponents). *Adjusted* applies the fact's combinator to each group's\nstrongest contribution:\n\n- weakest-link: a minimum can't be inflated by duplicates, so `adjusted\n== computed`;\n- noisy-OR: `max premise ≤ adjusted ≤ computed`, equal exactly when\nevery group has one member;\n- a group made of copies of one source gives the exact possible-worlds\nvalue (the guide's diamond adjusts to exactly `0.6`).\n\nThe values come from the evaluator itself: a new `pub(crate)\nAletheiaDB::trust_combination` in `src/db/trust.rs` returns the head's\ncombinator, value and per-source contributions from one `eval_scalar`\nmemo. So missing-confidence policies and the domination rule for\nretracted premises are never re-implemented.\n\n## 🚀 The Potential\n\n- An agent can say \"three sources agree, but they all trace to one press\nrelease\" instead of reporting 0.94.\n- An operator can sweep the store for confidence that is propped up by\nechoes before trusting a `min_confidence` filter.\n- The natural next step is an opt-in `NoisyOrDeduplicated` combinator\nthat applies this correction during evaluation. That changes computed\nvalues, so it needs an ADR, which is out of scope here.\n\n## 🔧 Also in this PR: trunk's layer ratchet was red\n\n`tests/module_layout.rs::upward_layer_edges_stay_within_the_ratchet`\nfails on trunk (`experimental -> db: 58 edges, budget 56`). Trust reach\n(#4047) merged after the ratchet (#4049). Two commits fix it without\ntouching the budget:\n\n1. `refactor(lineage)`: move `FactStatus` (a plain enum with no db\ndependency) into `core::lineage`, as a move-only commit.\n`db::lineage::FactStatus` keeps working through `pub use`.\n2. `fix(layout)`: `trust_propagation` and `premise_attestation` take it\nfrom `core`, and `contradiction_genealogy` imports `cap_ids` once\ninstead of calling it by full path twice. That is 3 edges fewer, and the\naudit adds 1, so the count is back to 56 = budget.\n\n## ⚠️ Risk\n\nLow. Read-only, with no writes, no stored state, no on-disk format and\nno new lock. The reads graph uses one `historical` read guard and each\nexamined fact takes one more. Everything is gated by\n`semantic-reasoning`, so a default build has none of it. The only core\nchanges are the `FactStatus` move (with a re-export) and the additive\n`pub(crate)` helper in the already-gated `src/db/trust.rs`.\n\n**Reachability (Lodestone #3995/#3994):** no shipped build turns on\n`semantic-reasoning`, so for now this is a Rust API only. A reader-class\nMCP tool `corroboration` is the obvious surface once #3995 is decided. I\ndidn't add it here because that would add another dead tool to\n`tools/list`.\n\n## ✅ Tests and gates\n\n- 25 new tests in `corroboration/tests.rs`: the guide's diamond,\nindependent sources, agreement with the evaluator, one entity cited at\ntwo versions, a premise that is an ancestor of another, transitive\nbridging, weakest-link, per-label policy, retracted premise, `Ignore`d\nmissing confidence, leaf/retracted/unknown facts, a correction\nre-routing evidence, audit order, limit/threshold, a nested echo, bound\nvalidation.\n- Proptests: union-find grouping vs a connected-components oracle;\nadjustment bounds; end-to-end over random lineage DAGs vs\n`computed_confidence` and an oracle that groups by dependency-closure\nintersection.\n- `cargo +1.100.1 clippy --workspace --all-targets` with the CI features\n+ `aletheiadb/nova`, `-D warnings`: clean. `cargo fmt --all -- --check`:\nclean.\n- `cargo check --lib --no-default-features` alone and with each of\n`semantic-reasoning`, `semantic-temporal` and `semantic-diagnostics`:\nclean.\n- `cargo test --lib --features semantic-reasoning,cypher`: 6145 pass.\n`cargo test --features\nconfig-toml,mcp-server,sharding-rpc,simulation,cypher`: all pass except\n`havoc_flush_deadlock::test_flush_deadlock_on_io_error`. That test fails\nin this sandbox only because it runs as root, so a `0o444` directory\ndoesn't stop writes. It's unrelated to this change.\n- `tests/module_layout.rs` (10/10, including the ratchet),\n`tests/documentation_validation.rs` (14/14), and the module's doc test\nall pass.\n\nDocs: plan `docs/plans/2026-12-15-corroboration-audit.md`, a new section\nin `docs/guides/trust-propagation.md`, `docs/FEATURES.md`, and\n`CHANGELOG.md` [Unreleased].\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-15T09:53:34-06:00",
          "tree_id": "fce30727a00c3c318034b82582c539bfee9f9b1b",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/4e4a13d3c5b7ea74604fd347b16f0df60a9ea3dd"
        },
        "date": 1797350843480,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 160.2918369897049,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 26.4662744553525,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 161.65682606589797,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 148.58369112879893,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 162.60462631146746,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 463862.5385061738,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}