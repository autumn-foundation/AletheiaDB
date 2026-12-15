{
  "lastUpdate": 1797295206983,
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
          "id": "7496eec43a8cad0c85e0cb539578a055167702d5",
          "message": "🪞 Echo: one crash-safe write for the registry sidecars (instances 5→1, mass -921 tokens) (#4056)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5R8PhED8JrCPP5mvzDCoD81z)_\n\nFive JSON registry sidecars each carried the same 20-line crash-safe\nwrite. They now call one function,\n`crate::db::durable_write::write_sidecar(path, bytes)`, which sits next\nto the existing `write_durable`. No behavior changes; no public API\nchanges (both functions are `pub(crate)`).\n\n## 🎯 Clone class: registry sidecar write\n\nDetector: `just clones` (jscpd 4, `.jscpd.json`: Rust in `src/` +\n`crates/`, tests excluded, min 70 tokens). jscpd groups 4 copies\n(snapshot, namespace and trust-policy each clone drift_alarm, ~290\ntokens per pair). The tenant copy is the same body with\n`.map_err(Error::Io)` on each step, which is why jscpd misses it.\n\n| Copy | Function |\n|---|---|\n| `src/db/snapshot.rs` | `SnapshotRegistry::save` |\n| `src/db/namespace.rs` | `NamespaceRegistry::save_serialized` |\n| `src/tenant/persist.rs` | `TenantManager::save_registry_locked` |\n| `src/experimental/reasoning/trust_propagation.rs` | `TrustRegistry`\nsave |\n| `src/experimental/temporal/drift_alarm.rs` |\n`DriftMonitorRegistry::save_locked` |\n\nEach copy does the same steps: create the missing parent, remove a stale\n`{stem}.tmp`, write and fsync the temp file, rename it over the target,\nthen (unix only) fsync the parent directory. Every step is a hard error.\n\n## 📜 History\n\n- **Co-change: none.** `git log -S'with_extension(\"tmp\")'` and `git log\n-S'File::open(parent)'` find only each copy's birth commit (#3637,\n#3662, #3728, #3748, #3780, July 2026). The copies were never edited\nafter that.\n- **Divergence: none.** The characterization tests pass unchanged\nagainst all five, before and after.\n- **Named rule:** the ordering is the Issue #488 P0.2 rule, written down\nin `atomic_write`'s doc comment (`src/storage/index_persistence.rs`) and\nin `src/db/durable_write.rs`. The copies say where they came from:\ntenant \"Mirrors the namespace / snapshot registry persistence\nconvention\", drift_alarm \"mirroring the `snapshots.json` sidecar\",\ntrust_propagation \"mirrors the snapshot registry\".\n- **Missed fix:** three other writers copy the same rule but skip the\ndirectory fsync: `ChainStore::rewrite`,\n`ChainStore::write_head_checkpoint` (`src/provenance_chain/store.rs`)\nand the sparse index save (`src/index/vector/sparse.rs`). Filed as #4055\nand left out of this PR, so the refactor changes no behavior.\n- `src/auth/store.rs` has the same body but creates the file 0600. It\nkeeps its own copy (a permission parameter would be a mode flag) and now\nhas a comment pointing to `write_sidecar`.\n\n## 💡 Hypothesis\n\nAll five encode one decision: how a registry sidecar reaches disk so\nthat a save that returned `Ok` survives a crash, and a save that\nreturned `Err` leaves nothing behind that the registry's rollback\ndoesn't cover.\n\n## 🔧 Change\n\n- `write_sidecar(path: &Path, bytes: &[u8]) -> io::Result<()>`: one\nfunction that takes data (path and bytes). No closures, no generics, no\nmode flags, no branching on the caller. Gated on `serde`, which is what\nevery caller is gated on.\n- `durable_write` now compiles on every target, so a wasm32 build with\n`serde` still links the callers. `write_durable` keeps its native-only\ngate.\n- Each call site is now one line: `write_sidecar(path, &serialized)?`\n(tenant adds `.map_err(Error::Io)`, which is what it already did at\nevery step).\n\n## 📊 Measurement (jscpd, same config)\n\n| | Before (84fa6390) | After |\n|---|---|---|\n| Copies of this body | 5 | 1 |\n| jscpd clones (repo) | 233 | 229 |\n| Duplicated tokens (repo) | 36,402 | 35,481 (−921) |\n| Duplicated lines (repo) | 3,631 | 3,545 |\n| Concepts | 5 inline bodies × 8 steps | 1 fn, 2 params, 0 type params,\n0 caller branches |\n\nProduction code: +64 / −129. The leftover jscpd pairs among these files\n(~105 tokens) are each registry's `log_registry_warning` / `quarantine`\nhelpers, a different clone class, not touched here.\n\n## Tests\n\n- Commit 1 (`abb96b7b`) adds only characterization tests, one per copy.\nEach covers: the missing parent gets created, a stale `*.tmp` is\nreplaced and gone, and a later save overwrites the earlier one. All\npassed against the old code.\n- Commit 2 makes the merge, with those tests unchanged, and adds unit\ntests for `write_sidecar` in `src/db/durable_write/tests.rs`, including\na parent path that is a file (must fail).\n- The existing `insert_rolls_back_on_save_failure` (snapshot) still\ncovers the error path.\n\n## 🔬 Reproduce\n\n```bash\njust clones   # target/jscpd/jscpd-report.json\ngit log --format='%h %ad %s' --date=short -S'with_extension(\"tmp\")' -- src/db/snapshot.rs src/db/namespace.rs src/tenant/persist.rs src/experimental/reasoning/trust_propagation.rs src/experimental/temporal/drift_alarm.rs\ngit log --format='%h %ad %s' --date=short -S'File::open(parent)' -- <same files>\ncargo test --lib --features \"config-toml,semantic-reasoning,semantic-temporal\" sidecar\n```\n\n## Gate run locally\n\n- `cargo fmt --all`: clean.\n- `cargo clippy --workspace --all-targets` with CI's `CLIPPY_FEATURES`\nplus `semantic-reasoning,semantic-temporal`, `-D warnings`: clean.\n- `--all-features` could not build here: `ort-sys` needs to download\nonnxruntime from a host the sandbox blocks.\n- `cargo check --no-default-features`: no new warnings.\n- `cargo test --lib --features\n\"config-toml,mcp-server,sharding-rpc,simulation,cypher,semantic-reasoning,semantic-temporal\"`:\n7,179 passed, 0 failed, 12 ignored.\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-14T18:21:19-06:00",
          "tree_id": "1fa8699d1add2857a44c0ba83b1e7af75a0e0af6",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/7496eec43a8cad0c85e0cb539578a055167702d5"
        },
        "date": 1797295206983,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 149.95146215961503,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 25.759503155101417,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 177.67894687246405,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 146.334987133686,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 159.86950872652062,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 449358.78534741857,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}