{
  "lastUpdate": 1797107521723,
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
          "id": "9b41b368406e4b8039a95222ea9c7de6063817c2",
          "message": "🌟 Nova: Premise Attestation (is the evidence behind this conclusion untampered?) (#4025)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RS8SEky5s3WW4g7cU2Tahjq)_\n\n## 💡 The Spark\n\nWe have two features that each answer half of \"can I trust where this\ncame from?\", and they have never met:\n\n- **Derivation lineage** (#3371) names every fact version a conclusion\nwas derived from.\n- **The provenance hash chain** (#3351) proves one entity's stored\nhistory still matches what was sealed at commit.\n\n`verify_chain` is all-or-nothing: one forged bystander fails it for\nevery conclusion in the database. `verify_entity_chain` is per entity,\nso an agent would have to walk the closure, verify each entity, check\nthat the exact *pinned version* was sealed, and decide what \"not sealed\nyet\" means. Nobody does that, so no conclusion can be cited with proof\nthat its evidence wasn't edited after the fact.\n\n## 🛠️ The Feature\n\n`AletheiaDB::attest_premises(&PremiseAttestationQuery)` in\n`src/experimental/reasoning/premise_attestation.rs`, behind\n`semantic-reasoning`.\n\n```rust\nlet root = db.node_lineage_ref(summary).ok_or(\"no live version\")?;\nlet report = db.attest_premises(&PremiseAttestationQuery::new(root).with_max_depth(8))?;\nmatch report.verdict {\n    AttestationVerdict::Intact => { /* cite report.chain_head as the anchor */ }\n    AttestationVerdict::Incomplete => { /* report.unvouched(), report.lineage_truncated */ }\n    AttestationVerdict::Tampered => { /* report.tampered() names the forged facts */ }\n}\n```\n\nFor the conclusion (depth 0) and every upstream premise version it\nreports:\n- **seal**: `sealed { seq }` for that exact version, `pending` (sealer\nhasn't reached it, so retry), or `predates_chain` (committed before the\nchain was enabled);\n- **integrity**: the entity-scoped chain check (`verified`,\n`not_in_chain`, `broken { earliest_broken_seq, reason }`), run once per\ndistinct entity;\n- the fact's current status (`current` / `superseded` / `absent`), so a\nretracted premise is still vouched for at its pinned version.\n\nVerdict: `tampered` if any check broke; `intact` if every fact is sealed\nand verified and the closure wasn't truncated; otherwise `incomplete`.\nThe chain head is read **after** every check, so every reported `seq <=\nchain_head.seq`, and `verify_chain_against(&report.chain_head)` later\nproves the attested state wasn't rolled back.\n\nPlan (the spec): `docs/plans/2026-12-12-premise-attestation.md`. Also\nCHANGELOG [Unreleased], `docs/FEATURES.md`, and a section in\n`docs/guides/provenance-hash-chain.md`.\n\n## 🚀 The Potential\n\nAn LLM that cites a conclusion can cite its receipt: \"this rests on 7\nfacts, all sealed at or before chain head 1042, none altered since.\"\nThat's the provenance story AletheiaDB pitches for LLM memory, scoped to\nthe one answer the agent is about to give rather than the whole\ndatabase. A natural next step is a reader-class MCP tool. I held it back\nuntil #3995 (experimental tools listed but dead in shipped builds) is\ndecided.\n\n## ⚠️ Risk\n\nLow.\n- Read-only: no write, no stored state, **no new lock, no lock-order\nchange, no on-disk format change**.\n- Additive core: `EntityIndex::sealed_record` and\n`ProvenanceChain::sealed_seq` (which sealed transaction binds one exact\nversion, O(versions of the entity) under the sealer's existing `inner`\nmutex), plus two `pub(crate)` accessors in `src/db/chain.rs` compiled\nonly with `semantic-reasoning`.\n- The `historical` read guard that reads commit times is released before\nany chain call, because the chain's entity check takes `historical`\nitself.\n- Needs `ChainConfig::enabled`; otherwise `FAILED_PRECONDITION`, the\nsame answer `verify_chain` gives. Unknown or mismatched root version →\n`NOT_FOUND` via `Error::classify`.\n\n## 🧪 Tests (SPEC → RED → GREEN)\n\n24 tests in `premise_attestation/tests.rs` plus one for\n`EntityIndex::sealed_record`:\n- **Proptests:** `verdict_of` equals its definition and doesn't depend\non order; monotone (adding a broken fact always gives `tampered`, adding\na vouched fact never changes the verdict); **end to end over random\nlineage DAGs**: untouched, every root is `intact` and attests exactly\nits ancestor set, and after forging one stored version exactly the roots\nwhose closure reaches it turn `tampered`, with only the forged fact\nnamed.\n- Forged premise 2 hops up, forged conclusion, and a forged bystander\noutside the closure (stays `intact` while `verify_chain` fails); depth\nand limit truncation give `incomplete`; `AS OF` excludes lineage\nrecorded later; superseded and retracted premises; edge premises; two\nversions of one entity share one check; chain disabled; root not found\nor of another entity.\n- Mutation check: turning off the `Broken` branch fails 3 of the tamper\ntests.\n\n## Gate run locally\n\n- `cargo +1.100.1 clippy --workspace --all-targets --features <CI clippy\nfeatures>,aletheiadb/nova -- -D warnings`: clean\n- `cargo fmt --all`: clean\n- `cargo xtask ci features`: 20/20 pass\n- `cargo test --lib --features\nsemantic-reasoning,config-toml,mcp-server`: 6284 pass, 1 fail. The\nfailure is `query_tool_reports_each_namespace_error`, which needs\n`cypher`; it passes with `cypher` on.\n- Doc test, `documentation_validation`, `module_layout`: pass\n- No benchmark: this is an audit call, not a hot path.\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-12T14:01:28-06:00",
          "tree_id": "39c1bab1dda81181870bb5dcf88e4e559fbe2ab5",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/9b41b368406e4b8039a95222ea9c7de6063817c2"
        },
        "date": 1797107521722,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 153.02734757315977,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 16.949750434838002,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 161.666012120763,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 139.1884452057902,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 162.62593706745827,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 348299.20975439844,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}