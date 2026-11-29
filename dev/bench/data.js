{
  "lastUpdate": 1795983870845,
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
          "id": "ca3f66e6ccb7b3d7293d2c4cc32d337dd9ba6ef7",
          "message": "docs(unsafe): add missing SAFETY comments and guard test (#3884) (#3901)\n\n## Summary\nFixes #3884.\n\n- Add `// SAFETY:` comments to the production `unsafe` sites: HNSW\nmetric callback, `HnswIndex` `Send`/`Sync`, graph index `Mmap::map`,\nthree vector-deserialization copies, and two sites whose label was too\nfar above the `unsafe`.\n- Reword the `HnswIndex` rationale: soundness depends on usearch's\nthread-safe search, not only on the `RwLock`.\n- Label the ring-buffer test reset helper. Remove its stale `# Safety`\ndoc (it is a safe fn).\n- Add `tests/unsafe_safety_comments.rs`. It fails when a production\n`unsafe` site has no `// SAFETY:` comment (or `/// # Safety` doc heading\nfor `unsafe fn`). It skips test files and inline `#[cfg(test)]` modules,\nand it keeps scanning after them.\n\n## TDD\n- Red: the guard failed on the unlabelled sites.\n- Green: comments added, guard passes.\n- Refactor: comments shortened (ASD-STE100 style). Guard hardened after\nreview.\n\n## Test plan\n- [x] `cargo test --test unsafe_safety_comments`\n- [x] `cargo test --lib hnsw::tests`, `cargo test --lib ring_buffer`\n- [x] `cargo clippy --all-targets -- -D warnings`\n\nNo behavior change. Miri not run (comments only).\n\n🤖 Generated with [Claude Code](https://claude.com/claude-code)\n\nhttps://claude.ai/code/session_01MxDNjmiUkHTB3XDTVNbmsZ\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-11-29T14:06:40-06:00",
          "tree_id": "67e30e11dfb18dff8641c4cdaf5c6a27222de654",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/ca3f66e6ccb7b3d7293d2c4cc32d337dd9ba6ef7"
        },
        "date": 1795983870845,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 129.39614047581495,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 13.035693599754113,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 172.98801688411606,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 140.90570678080675,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 172.15667203544882,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 269074.5844687867,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}