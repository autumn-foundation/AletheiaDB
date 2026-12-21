{
  "lastUpdate": 1797825413086,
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
          "id": "2b5fa766bc83a3ba909efdec933b273b8e894150",
          "message": "🌟 Nova: Source Re-rating Preview (what if this source is wrong?) (#4095)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RTuAsxbGktubQTidYSp7pQn)_\n\n## 💡 The Spark\n\nAn agent's memory is fed by many sources: a scraper, a tool, another\nmodel, a person. Trust propagation already turns their declared\nconfidences into a computed confidence for every derived conclusion. But\nsooner or later the agent learns that one source is worse than it\nthought (\"the scraper misreads tables\") or better (\"the registry was\nright all along\"). A provenance filter tells it *which facts* that\nsource wrote. Nothing tells it **which of its conclusions would cross\nits action line if it re-rated that source, and by how much**.\n\nRetraction preview (#4011) answers only the extreme case: confidence\nzero, per fact. This is the general case, per source.\n\n## 🛠️ The Feature\n\n```rust\nuse aletheiadb::experimental::reasoning::retraction_preview::SourceRatingQuery;\n\nlet preview = db.preview_source_rating(\n    &SourceRatingQuery::new(\"scraper\", 0.2).with_threshold(0.7),\n)?;\n// preview.rated: the scraper's facts the trust evaluator actually reads\nfor i in &preview.impacts {\n    // i.fact: i.before -> i.after (i.change()), i.depth hops away,\n    // i.crossing = Some(Falling | Rising) if it crosses 0.7\n}\n```\n\n- **Rated facts** are the facts some lineage record cites whose visible\nhead is a live leaf with provenance source exactly `source`. That is\nprecisely the set of the source's declared confidences the evaluator\nreads: a derived fact's own declared confidence is ignored, a retracted\nfact scores 0, an uncited fact feeds nothing. The head decides, so a\nfact the scraper wrote and the registry later confirmed belongs to the\nregistry.\n- **Candidates** are the trust dependents of the rated facts (ADR-0076,\nhead-following, so conclusions that cite an old version still count).\n- **`after`** comes from the same scalar evaluator as\n`computed_confidence`, with each rated head's declared confidence\nreplaced by `c`. It equals what `computed_confidence` reports once each\nrated fact is really rewritten with confidence `c`. Works both ways:\ndowngrade (falling crossings) and vindicate (rising crossings).\n\nHow: `src/db/trust.rs`'s private `Hypothesis` (a retraction predicate)\nbecame a two-hook struct, adding `rerated: Fn(VersionId) -> Option<f64>`\nwhere a leaf is scored. Keyed on the head version, so a concurrent write\nthat moves a head is simply not re-rated rather than mis-rated.\n`computed_confidence_if_retracted` keeps its signature.\n\n## 🚀 The Potential\n\n\"How much should I still believe this?\" becomes a question an LLM can\nask *before* it changes anything: rate a source down, see which\nconclusions fall below the line it acts on, and decide whether to\nre-derive them, seek corroboration, or hold off. The same hook extends\nto per-fact re-rating and to \"what if this model's outputs were 0.5?\"\nsensitivity sweeps.\n\n## ⚠️ Risk\n\nLow. Read-only, no new lock, no stored state, no on-disk change. Behind\n`semantic-reasoning` (`src/db/trust.rs` is wholly gated by it), so the\ndefault build is untouched. **No new module and no new `crate::` edge up\nthe layer map**: the API lives in the existing `retraction_preview.rs`\n(experimental→db stays at 52/52). No MCP tool (experimental cohorts ship\nin no build yet, #3995).\n\n## Tests (17 new)\n\n`src/experimental/reasoning/retraction_preview/source_rating_tests.rs`:\ndowngrade and vindicate with crossings, noisy-OR keeps other sources'\nweight, ordering by absolute change, derived / uncited / retracted facts\nnot rated, missing confidence rated, head decides the source,\nold-version citations follow the head, edge claims, unchanged count,\n`max_depth` truncation, read-only, invalid arguments, and a **proptest\nover random lineage DAGs** (mixed sources, both combinators, all three\nmissing-confidence policies): the rated set equals the cited leaves from\nthe source, and every `after` equals `computed_confidence` after the\nrated facts are really rewritten; no unreported fact moves.\n\nMutation checks: disabling the re-rating hook fails 10 of 17; dropping\nthe \"derived facts are not rated\" rule fails 2 (incl. the proptest).\n\n## Gate (local)\n\n- `cargo +1.100.1 clippy -p aletheiadb --all-targets --features\nconfig-toml,mcp-server,sharding-rpc,simulation,semantic-reasoning,cypher\n-- -D warnings`: clean\n- `cargo fmt --all -- --check`: clean\n- `cargo test --lib` with the CI features + `semantic-reasoning`: 7106\npassed, 0 failed\n- `--test module_layout` (layer ratchet) and `--test\ndocumentation_validation`: pass\n- `cargo check --features semantic-reasoning` /\n`semantic-retrieval-fusion`: pass\n\nDocs: plan `docs/plans/2026-12-20-source-rating-preview.md`, a section\nin `docs/guides/trust-propagation.md`, `docs/FEATURES.md`,\n`CHANGELOG.md` [Unreleased].\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-20T21:46:04-06:00",
          "tree_id": "860215ea96a71777372a4acc6ca0779511c8f17f",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/2b5fa766bc83a3ba909efdec933b273b8e894150"
        },
        "date": 1797825413086,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 279657.97839372576,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 16.483211199235388,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 109.00685947534662,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 95.9933830363859,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 105.5861131169975,
            "unit": "ns"
          },
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 103.42890303964616,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}