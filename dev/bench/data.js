{
  "lastUpdate": 1797276091009,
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
          "id": "84fa63901ce57ec876b57e7c5fa954623c921d4f",
          "message": "🚦 Semaphore: per-job target cache keys, no Windows target save (Windows test cell −13 min save, cache-key collisions 2 → 0) (#4048)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RMPLtipSTGWFqtL6PrQmvQj)_\n\n## 🎯 Verdict path\n`ci.yml` on a PR. The slowest required check is **Test Suite\n(windows-latest, stable)**: median **73.8 min** (p90 79.6) over the last\n25 green PR runs. Next are macOS stable (47.3), Code Coverage (42.6) and\nubuntu (30.1).\n\n## 🌡️ Symptom\nTiming decomposition of the Windows stable cell (5 runs): `Run tests`\n62.8 min, **`Post Cache cargo build` 13.3 min**. The post step is the\n`target` cache save. It runs on every PR job.\n\nCache audit (`just ci-cache-audit`, which reads the job logs):\n\n| Job | Restores of `target` | Crates compiled on a \"hit\" | Saved size |\n|---|---|---|---|\n| Test Suite windows (both) | **0 of 12** | n/a | 9.9 GB, every run |\n| Test Suite macOS stable | 2 hits of 6 | **579 of 579** | 2.6 GB |\n| Test Suite ubuntu nightly | 3 hits of 6 | **583 of 583** | 20.2 GB |\n| Test Suite ubuntu stable | 4 hits of 6 | 489 to 551 of 583 | 20.2 GB |\n| 60-second demo (quickstart.yml) | restores whichever entry is there |\n| |\n\n## 🔍 Diagnosis\n**Cache correctness** (test-infra, not product). One key,\n`<os>-v2-cargo-build-target-<Cargo.lock hash>`, was shared by ci test\nstable, ci test nightly, cypher-compat, feature-matrix, quickstart and\neval-harness. A second key was shared by docs, benchmark and the nightly\nprofile job. The first job to save won. Every other job restored a\ntarget dir built by another rustc or another feature set, so the restore\nwas reported as a hit and cargo rebuilt everything. The key names\nneither the toolchain nor the job.\n\nThe same collision explains the **Quickstart TTFQ red on trunk\nfa9e3d7**. The demo job has no free-disk step. It restored the ~20 GB\ntest-suite target and failed in the cache step with\n`System.IO.IOException: No space left on device`. Earlier demo runs\nrestored a 631 MB entry saved by a smaller job and passed.\n\nWindows has a separate problem. Its 9.9 GB target fills the 10 GB repo\ncache quota on its own, so it is evicted before any later job can read\nit. All 12 sampled saves were wasted, at a median 13.3 min each.\n\n## 🔧 Treatment\n- Each `target` cache is keyed by workflow and job\n(`v3-cargo-build-<workflow>-<job>-…`). The test matrix key also includes\n`matrix.rust`. The mcp-roundtrip pair still shares a key on purpose,\nbecause both jobs run the same build.\n- The Windows test cells skip the `target` cache (`if: runner.os !=\n'Windows'`).\n- Regression guard: `cache_keys_are_per_job` in\n`crates/xtask/src/tests.rs`. It fails on a shared key outside the\nallowlist, on a test-matrix key without `matrix.rust`, and on a Windows\nsave.\n- Harness: `just ci-cache-audit [runs] [workflow]`\n(`scripts/ci_cache_audit.py`). It is read-only and uses `gh api` GETs.\n\nNo retries, no timeout changes, no new actions and no new CI spend.\nBranch protection and required checks are untouched.\n\n## 📊 Measurement\n- **Baseline** (6 to 25 PR runs, the audit above): Windows stable job\nmedian 73.8 min, of which 13.3 min is the cache save; Windows hit rate\n0/12.\n- **Expected after**: the Windows stable cell drops by about the save\ntime, roughly 74 → 61 min (−18%), and it remains the critical path. The\nafter-number will be this PR's own CI run, measured with `just\nci-cache-audit`. I will post it here, and if the cut misses 15% I will\nsay so.\n- **After (this PR's CI, run on b2ad0a1, one sample)**: Windows stable\n66 min with a 0 s cache save (baseline median 73.8, save 13.3 min).\nWindows nightly took 51 min (baseline 75). macOS and ubuntu stayed in\ntheir usual range. On one sample, wall time is down 11% on the critical\npath. The save step is gone entirely, but \"Run tests\" varies by ±8 min\nbetween runs, so the 15% bar is not shown yet. I'll re-measure with\n`just ci-cache-audit` once trunk has a few runs with this change.\n- **Revert check**: with trunk's workflows restored (`git stash --\n.github/workflows`), `cargo test -p xtask cache_keys_are_per_job` fails\nwith `target cache key ${{ runner.os }}-cargo-build-target-… is shared\nby [benchmark.yml/benchmark, docs.yml/build-docs,\nnightly.yml/performance-profile]`. With this PR it passes. `cargo test\n-p xtask` passes all 98 tests.\n\n## 🔬 Reproduce\n```\njust ci-cache-audit 6            # per-job restore/save/size/post-save/compile counts\ncargo test -p xtask cache_keys_are_per_job\n```\n\n## Other trunk reds found (not in this PR)\n- **Documentation › Publish**: red on every trunk push since 2026-07-19.\n`peaceiris/actions-gh-pages` push gets `403 Permission to … denied to\ngithub-actions[bot]`, because the job has no `permissions: contents:\nwrite` and the repo default token is read-only. Fixing it would publish\nto GitHub Pages, so it needs Mark's go-ahead.\n- **Docker Image › Build and push (multi-arch)**: has not passed on\ntrunk in 300 runs. The linux/arm64 build of `simsimd 6.5.16`\n(`c/dispatch_f16.c`) fails under bookworm's gcc 12: `inlining failed in\ncall to 'always_inline' 'vdotq_s32': target specific option mismatch`.\nThis is the release path (docker.yml/Dockerfile), so it needs Mark's\ngo-ahead.\n\nhttps://claude.ai/code/session_014SDXs14bZvyaJhREbrnBwC\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-14T12:33:07-06:00",
          "tree_id": "8803854a7aaec55892dfa5ee2a442c06a0008eb4",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/84fa63901ce57ec876b57e7c5fa954623c921d4f"
        },
        "date": 1797276091008,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 155.85935745018023,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 17.23822358516493,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 157.26705313604845,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 148.63076717618728,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 167.86900272057446,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 349496.90249232936,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}