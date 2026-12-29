{
  "lastUpdate": 1798585016544,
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
          "id": "3bc4299fbce05ca44798014cb0b9ad6ae900a537",
          "message": "⚡ Bolt: keep the zstd contexts between cold records (history flush instructions -91%, bytes allocated -99.9%) (#4291)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RSaEGy9wkJuctmvnUQNLRrC)_\n\nMoving old history to disk (ADR-0089) spent 95% of its instructions on\nsetting up zstd, once per version. Each thread now keeps its zstd\ncontexts.\n\n## 🎯 Workload\n\nNew harness: `examples/bolt_cold_history_workload.rs`, through the\npublic API. It is a code graph with cold storage on: 660 nodes, 1,800\nedges, 20 revisions. It has three phases:\n\n- **flush**: `flush_history` moves 15,580 versions to disk.\n- **read**: read all symbols and calls at three old revisions, then 60\nfull histories.\n- **reopen**: close, open, and read one revision.\n\n## 📈 Profile\n\nBaseline on trunk `de63a0d`, share of instructions with everything it\ncalls:\n\n| Phase | Function | Share |\n|---|---|---:|\n| flush | `compression::compress` | 95.0% |\n| flush | of which: `memset` of new zstd match tables | 89.9% |\n| flush | `encode_node_version` | 2.0% |\n| flush | redb inserts (node and edge tables) | 1.3% |\n| read | `compression::decompress` | 45.2% |\n| read | `decode_node_version` + `decode_edge_version` | 28.8% |\n| reopen | `compression::decompress` | 21.7% |\n\nThe flush allocated 57.6 GB in total, about 3.7 MB per version.\n\n## 💡 Hypothesis\n\n`zstd::encode_all` makes a new streaming encoder for each version. That\nencoder does not know the input size, so it clears match tables for a 2\nMB window (about 800 KB) to compress a few hundred bytes.\n`zstd::decode_all` allocates a window of the same kind on each read,\nbecause the frame does not state its size.\n\n## 🔧 Change\n\nOnly `src/storage/compression.rs`:\n\n- Each thread keeps one `zstd::bulk` compressor and one decompressor. No\nnew dependency, no `unsafe`.\n- A new record states its content size, so zstd picks tables that fit,\nand a read decodes straight into a buffer of that size.\n- A frame without a size (records of older builds), or one that states\nmore than 64 MiB, goes through the streaming decoder as before. So a\nfalse size cannot cause a huge allocation.\n\n**On-disk bytes:** records are still standard zstd frames, with the same\nchecksum and the same level, but the bytes of a new record differ from\nbefore. Older records read as before. The streaming decoder that older\nbuilds use reads the new ones; a test covers both directions at the\nframe level.\n\n## 📊 Measurement\n\nSame machine, same session. The digest of all answers\n(`f1497319b899c779`) and the size of `cold.redb` (8,916,992 bytes) did\nnot change.\n\n| Phase | Counter | Before | After | Delta |\n|---|---|---:|---:|---:|\n| flush | callgrind `Ir` | 13,634,817,720 | 1,204,443,840 | **-91.2%** |\n| flush | DHAT bytes | 57,642,842,255 | 59,115,576 | **-99.9%** |\n| flush | DHAT blocks | 885,567 | 838,780 | -5.3% |\n| read | callgrind `Ir` | 392,423,258 | 263,227,680 | **-32.9%** |\n| read | DHAT bytes | 29,478,027,404 | 20,336,653 | **-99.9%** |\n| read | DHAT blocks | 355,824 | 323,395 | -9.1% |\n| reopen | callgrind `Ir` | 644,567,695 | 539,176,497 | **-16.4%** |\n| reopen | DHAT bytes | 23,987,801,545 | 73,614,795 | **-99.7%** |\n\nA second callgrind run of flush and read was within 1% of these for both\nbuilds. DHAT values are the difference between runs that stop after each\nphase.\n\nThe saving per record is close to fixed, so the share is smaller for\nlarge records. A thread that reads or writes cold records keeps its\ncontexts until it ends.\n\n## 🔬 Reproduce\n\n```bash\ncargo build --profile bench --example bolt_cold_history_workload\nB=target/release/examples/bolt_cold_history_workload\nfor p in flush_phase read_phase reopen_phase; do\n  valgrind --tool=callgrind --toggle-collect=\"*$p*\" --callgrind-out-file=/tmp/$p.out $B\ndone\nfor s in 0 1 2 3; do BOLT_STOP=$s valgrind --tool=dhat --dhat-out-file=/tmp/dhat$s.out $B; done\n```\n\nCheck out the first commit of this branch for the baseline.\n\n## ✅ Verification\n\n- New tests in `src/storage/compression/tests.rs`: size in the header,\nold and new frames mixed, kept context gives the same bytes as a new one\n(also after a bad record and a level change), false sizes.\n- `cargo fmt`, and clippy with CI's feature set on 1.100.1: clean.\n`--all-features` cannot build in this sandbox (the `ort-sys` download).\n- `cargo test` with CI's features, and `-p aletheia-server`: pass. Two\nI/O-fault tests (`test_flush_deadlock_on_io_error`,\n`test_metadata_corruption_on_error`) fail as root; both pass as a normal\nuser.\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-29T16:35:46-06:00",
          "tree_id": "0443362ed600562f167653a4791c11b5e43ec804",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/3bc4299fbce05ca44798014cb0b9ad6ae900a537"
        },
        "date": 1798585016544,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 283449.4201814445,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 12.981818210225136,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 138.5220715967513,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 125.50540044501884,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 137.87540974729976,
            "unit": "ns"
          },
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 131.16531433524574,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}