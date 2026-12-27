{
  "lastUpdate": 1798404221679,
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
          "id": "9339af3621f1fe287e00b78a782142e325c6f5cb",
          "message": "Use crates.io Trusted Publishing for releases (#4251)\n\n## Summary\n\nSwitch the crates.io release job to GitHub OIDC with the pinned official\ncrates.io authentication action. The job can run only after the GitHub\nrelease binaries are built from a version tag. Its environment permits\nversion tags, and OIDC permission is scoped to that job. Cargo verifies\nand publishes the locked crate with the short-lived credential.\n\nThe crates.io registry is configured to trust\n`autumn-foundation/AletheiaDB`, `release.yml`, and the `crates-io`\nenvironment. Its public metadata confirms Trusted Publishing is required\nfor new versions.\n\nThis also fixes the existing all-feature lint failures by reusing the\nboxed MCP tool-error type, shrinking the cursor page-position enum, and\nchecking row errors as the parallel-query benchmark counts them.\n\n## Verification\n\n- The workflow regression tests fail on the old stored-token\nconfiguration and pass with the tag-gated OIDC job.\n- All-features Clippy on Rust 1.100.1, formatting, full default tests,\nand all xtask tests.\n- Seventeen MCP cursor and resume tests and the query cursor paging\nCriterion smoke benchmark.\n- Verified the sole registry publisher, the registry's trusted-only\nflag, and the GitHub environment's tag policy through their APIs. The\nnext version tag will exercise the live token exchange and upload.\n\n[Crates.io Trusted\nPublishing](https://crates.io/docs/trusted-publishing)",
          "timestamp": "2026-12-27T14:32:01-06:00",
          "tree_id": "c050903e3d9414a7c382ed1f8bde8d0dd3e2eee0",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/9339af3621f1fe287e00b78a782142e325c6f5cb"
        },
        "date": 1798404221678,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 317013.2224979307,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 17.96974133149589,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 121.66673856360693,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 106.3086318431839,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 120.45494751804394,
            "unit": "ns"
          },
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 114.14759676463068,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}