{
  "lastUpdate": 1798078122107,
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
          "id": "0f731023176fe5a8e556e70a8df08cd36bf1b35a",
          "message": "fix(release): restore ARM64 images and documentation publishing (#4154)\n\nBuild and smoke-test the ARM64 and AMD64 images on native runners. Restore the rustdoc publisher's access to gh-pages and preserve the benchmark files. Fix the release checks for optional features and steady-state allocations.",
          "timestamp": "2026-12-23T20:03:21-06:00",
          "tree_id": "16737c7d155779ff7c9fbab1c4cc923879283fca",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/0f731023176fe5a8e556e70a8df08cd36bf1b35a"
        },
        "date": 1798078122107,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 268143.675751907,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 12.946735628934242,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 130.48673970328238,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 112.6057675003947,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 126.99538814262229,
            "unit": "ns"
          },
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 130.01991796911955,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}