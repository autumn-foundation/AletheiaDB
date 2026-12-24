{
  "lastUpdate": 1798097859188,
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
          "id": "510392e51d1cf6a30d18f7fbfe24952330a395df",
          "message": "🪞 Echo: one read_sidecar for the registry sidecar loads (instances 5→1, mass -623 tokens) (#4113)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5R2FQqfx8WR6onZGNrGCUfwL)_\n\nFollow-up to #4056, which merged the five registry sidecar **writes**\ninto `write_sidecar`. This PR does the same for the matching **load**.\n\n## 🎯 Clone class: \"registry sidecar load\"\n\n5 instances of one load-or-quarantine flow (read → NotFound = first run;\nread error / parse error / future version → warn, rename to\n`{path}.corrupt`, start empty):\n\n| Copy | Load block | Quarantine + log helpers |\n|---|---|---|\n| `src/db/snapshot.rs` | `SnapshotRegistry::open` |\n`quarantine_corrupt_registry`, `log_registry_warning` |\n| `src/db/namespace.rs` | `NamespaceRegistry::open` | same two |\n| `src/experimental/reasoning/trust_propagation.rs` |\n`TrustRegistry::open` | same two |\n| `src/tenant/persist.rs` | `load_registry` (early-return form) |\n`quarantine_corrupt` (+ `log_registry_warning`, kept: it also warns on\nbad tenant ids) |\n| `src/experimental/temporal/drift_alarm.rs` |\n`DriftMonitorRegistry::open` | `quarantine` (silent: no warnings) |\n\nDetector: jscpd 4. Repo config (`just clones`, min 70 tokens) only\ncatches the helper pairs (~105 tokens each, e.g.\n`db/snapshot.rs:501-510` ↔ `trust_propagation.rs:780-789`), because each\nload block has its own message strings. A focused run at min 40 tokens\nover the five files finds the load blocks too: 17 clones, 1,407\nduplicated tokens. Snapshot, namespace and trust are detected as textual\ncopies. Tenant (early returns) and drift (no logging) have the same\nsemantics but a different shape, so I found them by reading the code.\n\n## 📜 History\n\n- **Co-change: none.** `git log -G quarantine` shows each copy born once\nand never edited since (#3637 snapshot 2026-07-15, #3662 namespace\n07-17, #3728 drift 07-19, #3748 trust 07-20, #3780 tenant 07-24). Later\ncommits are the Phase 2/3 layout moves only.\n- **Named rule:** the copies call themselves one rule. drift_alarm.rs:\n\"mirrors #3370\" (twice). namespace.rs: \"same temp→fsync→rename +\nquarantine-on-corrupt pattern as `snapshots.json`\".\ntrust_propagation.rs: \"mirrors the snapshot registry's\n`log_registry_warning`\". #4056 already merged the write half of this\nrule on the same evidence.\n- **Missed fix (sort of):** drift says it mirrors #3370, but it shipped\nwithout any warning. A corrupt `drift_monitors.json` drops every monitor\nwith no message. The other four log. This PR gives drift the same\nwarning (CHANGELOG `Fixed`). The change is log-only: the file outcome\nand the `quarantined` flag are unchanged and pinned by tests.\n- **Divergence: none deliberate.** Message wording differs (\"starting\nempty\" vs \"starting with an empty registry\"), but that was never a\ndecision. The merged version uses the longer form for all five.\n\n## 💡 Hypothesis\n\nOne decision, written five times: *a registry sidecar that cannot be\nused must never brick startup; keep its bytes aside and start empty*\n(#3370). It belongs next to `write_sidecar`, in\n`storage::durable_write`.\n\n## 🔧 Change\n\n```rust\npub(crate) enum SidecarRead<T> { Missing, Loaded(T), Quarantined }\npub(crate) fn read_sidecar<T: DeserializeOwned>(\n    path: &Path, registry: &str, max_version: u32, version_of: impl FnOnce(&T) -> u32,\n) -> SidecarRead<T>\n```\n\nAll the parameters are data: the path, a name used in warnings, the\nnewest version the build reads, and one accessor closure. There are no\nboolean or mode parameters, and no branch depends on which caller is\nasking. Drift is the only caller that needs `Quarantined` as distinct\nfrom `Missing` (it reseeds `next_id`), so the outcome is an enum. Every\ncall site is a call followed by a `match`/`if let` on that enum.\n\nCommits: (1) characterization tests only, which pass on trunk; (2) the\nmerge. The tests are unchanged between the two.\n\n## 📊 Measurement\n\n| | Before | After |\n|---|---|---|\n| Load-flow instances | 5 | 1 |\n| Quarantine fns | 5 | 0 (inside `read_sidecar`) |\n| Sidecar log helpers | 4 | 1 (+ tenant's, used for bad ids) |\n| Concepts (load blocks + helper fns) | 14 | 4 (`read_sidecar`,\n`SidecarRead`, `log_sidecar_warning`, tenant helper) |\n| Mode / caller-identity params | — | 0 |\n| jscpd focused (min 40, 5 files) | 17 clones / 1,407 tok | 11 / 784\n(**-623 tokens**; the rest is path/save code outside this class) |\n| jscpd repo (`just clones`) | 225 / 35,010 tok | 223 / 34,800 |\n| Production diff | | +143 / −290 |\n\nAPI diff: every item touched is private or `pub(crate)`, so the public\nsurface is unchanged. `cargo public-api` isn't installed in the sandbox.\n\n## 🧪 Tests\n\nNew characterization tests, one per registry, each with the same doc\nheader naming the clone class. They cover a missing file (empty, nothing\nmoved, drift `was_quarantined() == false`), a future version →\n`*.corrupt`, and an unreadable path → `*.corrupt`. For the unreadable\ncase they put a directory at the sidecar path, which fails to read even\nas root. That retires the \"can't test this arm as root\" note in\n`snapshot/tests.rs`.\n\n- `cargo clippy -p aletheiadb --all-targets --features\nconfig-toml,mcp-server,sharding-rpc,simulation,semantic-reasoning,semantic-temporal\n-- -D warnings`: clean\n- `cargo check --no-default-features` alone and with each of `serde`,\n`semantic-reasoning`, `semantic-temporal`: compiles\n- `cargo test --lib` (just-test features + semantic-reasoning +\nsemantic-temporal): 7,356 passed\n- Integration: `drift_alarm_e2e`, `multi_tenant_isolation`,\n`namespaces_pr1`, `snapshot_pin`, `warden_tenant_delete_reuse`: all pass\n\n`--all-features` clippy can't run here: ort-sys downloads from a blocked\nCDN. CI covers it.\n\n## 🔬 Reproduce\n\n```bash\njust clones\necho '{\"format\":[\"rust\"],\"minTokens\":40,\"reporters\":[\"json\"],\"output\":\"/tmp/jl\"}' > /tmp/jl.json\nnpx --yes jscpd@4 --config /tmp/jl.json src/db/snapshot.rs src/db/namespace.rs src/tenant/persist.rs \\\n  src/experimental/reasoning/trust_propagation.rs src/experimental/temporal/drift_alarm.rs\ngit log --format='%h %ad %s' --date=short -G quarantine -- src/db/snapshot.rs src/db/namespace.rs \\\n  src/tenant src/experimental/reasoning/trust_propagation.rs src/experimental/temporal/drift_alarm.rs\n```\n\nStill not merged (out of scope): `db/temporal_vector_sidecar.rs` and\n`db/schema_constraint.rs` quarantine to `*.corrupt-<micros>` after a\nCRC-checked binary load. Their format, file names and quarantine path\nall differ, so they are a different decision.\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-23T23:31:38-06:00",
          "tree_id": "f5476cde34075bc73ca40684b9a062a63dfec6c2",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/510392e51d1cf6a30d18f7fbfe24952330a395df"
        },
        "date": 1798097859188,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 286983.68852940726,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 17.373823531865813,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 108.66211845365542,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 101.69847046898796,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 109.52019898374698,
            "unit": "ns"
          },
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 105.21267663349781,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}