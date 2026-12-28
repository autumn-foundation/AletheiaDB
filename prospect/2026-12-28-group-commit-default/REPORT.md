# ⛏️ Prospect: does the default group commit need its 10 ms wait? (pursue 1 ms: worst-cell throughput 1.00x vs 0.95x line, MCP write 10.2 → 1.2 ms)

## 🎯 Question

A database opened by path commits with `GroupCommit { max_delay_ms: 10, max_batch_size: 200 }` (`durable_config_for_data_dir`, `src/config.rs`). That covers `AletheiaDB::open`, `ALETHEIADB_DATA_DIR` for every binary, tenants, and restore. A commit waits for a flusher that wakes every 10 ms, or at 200 waiting commits. Does that wait buy anything?

- **First assay:** wake the flusher on every commit instead (arm E).
- **Re-charter, fresh data:** keep the timer and make it 1 ms (arm B).
- **Decision:** the default setting. `docs/plans/2026-08-26-multi-reader-multi-writer.md` says the 10 ms default "should be revisited", and v0.6.0 still ships it.
- **Decider:** Mark.

## 🏁 Verdict

**Pursue the 1 ms timer.** It cleared every line. **Undetermined for a wake on every commit:** it missed two lines, and the 1 ms timer makes it unnecessary for now.

| Line (1 ms against 10 ms) | Result | Limit |
|---|---|---|
| Median commit latency, 1 writer, native / +0.5 / +2 ms disk | 0.12x / 0.16x / 0.27x | <= 0.50x |
| Commits per second, worst of 45 cells | 1.00x (256 writers, +0.5 ms) | >= 0.95x |
| p99 latency, worst cell up to 64 writers | 1.09x (64 writers, +10 ms) | <= 1.10x |
| Idle CPU, one database | 0.45% of a core (10 ms: 0.11%) | <= 1.0% |
| Acknowledged commits lost in 20 simulated power losses | 0 | 0 |

From 1 to 64 writers, 1 ms gives 1.6 to 8.5 times the commits per second. Through the release MCP server, `create_node` goes from 10.20 ms to 1.17 ms on this disk, and from 12.31 ms to 3.28 ms with 2 ms added to each fsync.

**What it costs:**
- **Tail latency at 256 writers.** p99 is 1.40x, 1.40x and 1.43x worse at native, +0.5 and +2 ms (27 to 33 ms becomes 39 to 47 ms). Throughput there does not change. I had seen this in the first data, so the p99 line covers up to 64 writers only, and says so.
- **More disk operations.** Under load, up to 8.5 times the fsyncs per second (97 to 823 for one writer on the native disk). A disk with a low operations quota, or flash wear, may matter.
- **More idle wakeups.** 50 open databases in one process use 12.6% of a core idle, against 4.1%.
- **Very slow disks.** At +25 ms (first data, not gated) 256 writers lost 14% throughput. 1 to 64 writers still gained.

## ⚖️ Pre-registration

- First assay: commit `22bbac2a`, before any apparatus or measurement.
- Re-charter: commit `1c73db76`, after the first data and before any of the second. It lists what I had already seen when I set the lines. The verdict uses only the second data.

## 🔍 Prior art

- The August plan measured `max_delay_ms` of 10, 5 and 1 at 8 and 32 writers for throughput, on one disk speed. It recorded no latency, idle cost or slow-disk result, and left the default open.
- PostgreSQL's `commit_delay` defaults to 0, and commits still group while an earlier flush runs ([docs](https://www.postgresql.org/docs/13/wal-configuration.html)). This assay shows the same grouping here: under E at 16 writers there is about one fsync for 9 commits.
- No earlier assay or open issue covers commit latency.

## 🧪 Apparatus

Branch `claude/project-thread-52mfpc`, folder `prospect/2026-12-28-group-commit-default/`. Non-production; it never merges. No file in `src/` changed: `max_batch_size: 1` gives arm E as plain configuration.

- `harness/`: a closed-loop commit generator on the shipped config, with only the durability mode replaced.
- `shim/shim.c`: an `LD_PRELOAD` library that counts fsyncs, adds a delay to each, and logs the durable length of each file.
- `run.py`, `crash.py`, `mcp_latency.py`, `verdict.py`, `verdict2.py`.

**Stubs (what this does not prove):**
1. Slow disks are a fixed sleep after a real fsync. Real disks vary, and slow down under a queue.
2. The sandbox disk ignores write barriers, so "native" is faster than most real disks.
3. Each transaction is one small node. Large transactions and mixed reads were not run.
4. A power loss is a kill, then a cut of each WAL segment to its last fsynced length. Torn sectors and lost directory entries are not simulated.
5. Writers are threads in one process on 4 shared vCPUs. The HTTP daemon was not measured.
6. Windows was not run. Its default timer can be coarser than 1 ms.
7. Encryption, replication and `AsyncBatched` were not run.

## 📊 Assay

Conditions: trunk `423847c`, rustc 1.100.1, release build, 4 vCPU cloud VM, one process at a time, 5 rounds with the arm order changed each round, no reruns. All runs are in `runs.tsv` (first, 420 cells) and `runs-2.tsv` (second, 450 cells).

Arms: A = 10 ms / 200 (shipped), E = 10 ms / 1 (wake on every commit), B = 1 ms / 200, S = `Synchronous`.

**Second assay (decides the verdict):**

```
+ms writers | commits/s A, B | B/A med [min max] | p50 us A, B | p99 us A, B | p99 B/A | fsyncs/s A, B
 0.0    1 |      97     823 |  8.48 [8.33 8.71] |  10278   1195 |  10503   1431 | 0.14 | 97 823
 0.0    2 |     194    1657 |  8.52 [8.43 8.71] |  10279   1194 |  10493   1380 | 0.13 | 97 828
 0.0    4 |     388    3252 |  8.37 [8.34 8.48] |  10302   1219 |  10570   1435 | 0.14 | 97 813
 0.0    8 |     776    6371 |  8.27 [8.07 8.43] |  10328   1237 |  10610   1464 | 0.14 | 97 798
 0.0   16 |    1543   12502 |  8.10 [7.87 8.23] |  10380   1277 |  10706   1535 | 0.14 | 96 783
 0.0   32 |    3081   23900 |  7.75 [7.49 7.83] |  10399   1321 |  10907   1892 | 0.17 | 96 755
 0.0   64 |    6107   40309 |  6.60 [6.34 6.77] |  10414   1468 |  11756   3554 | 0.30 | 96 700
 0.0  128 |   12077   31601 |  2.64 [2.60 2.67] |  10332   3408 |  14160  11381 | 0.80 | 94 682
 0.0  256 |   19307   19194 |  1.00 [0.97 1.01] |  11548   8744 |  33361  46561 | 1.40 | 99 732
 0.5    1 |      92     568 |  6.16 [5.89 6.24] |  10843   1756 |  11176   2086 | 0.19 | 92 568
 0.5    2 |     184    1122 |  6.08 [5.97 6.16] |  10849   1773 |  11069   2006 | 0.18 | 92 561
 0.5    4 |     368    2236 |  6.09 [6.03 6.17] |  10855   1777 |  11273   1962 | 0.17 | 92 559
 0.5    8 |     735    4417 |  6.02 [5.83 6.07] |  10881   1806 |  11600   2152 | 0.19 | 92 552
 0.5   16 |    1465    8587 |  5.88 [5.75 5.94] |  10942   1851 |  11480   2213 | 0.19 | 92 538
 0.5   32 |    2916   17050 |  5.82 [5.39 5.86] |  10982   1878 |  11675   2686 | 0.23 | 91 535
 0.5   64 |    5780   28584 |  4.93 [4.67 5.03] |  10990   2082 |  12378   4877 | 0.39 | 91 495
 0.5  128 |   11468   32157 |  2.80 [2.75 2.85] |  10893   3560 |  14713  10345 | 0.70 | 90 456
 0.5  256 |   19440   19401 |  1.00 [0.98 1.00] |  11707   9137 |  31541  44128 | 1.40 | 98 494
 2.0    1 |      81     303 |  3.74 [3.73 3.76] |  12333   3289 |  12595   3495 | 0.28 | 81 303
 2.0    2 |     162     604 |  3.74 [3.73 3.76] |  12361   3299 |  12599   3506 | 0.28 | 81 302
 2.0    4 |     324    1208 |  3.74 [3.71 3.76] |  12360   3301 |  12598   3487 | 0.28 | 81 302
 2.0    8 |     646    2393 |  3.70 [3.69 3.72] |  12392   3337 |  12662   3556 | 0.28 | 81 299
 2.0   16 |    1290    4719 |  3.66 [3.65 3.69] |  12418   3371 |  12744   3679 | 0.29 | 81 296
 2.0   32 |    2552    9296 |  3.63 [3.61 3.67] |  12498   3410 |  13034   3965 | 0.30 | 80 292
 2.0   64 |    5098   16334 |  3.21 [3.14 3.33] |  12502   3589 |  13854   7539 | 0.54 | 80 282
 2.0  128 |   10079   22134 |  2.20 [2.16 2.23] |  12377   5652 |  16138  10483 | 0.65 | 79 267
 2.0  256 |   18754   19042 |  1.02 [0.99 1.04] |  12830  10518 |  27321  39066 | 1.43 | 95 265
 5.0    1 |      65     158 |  2.43 [2.42 2.45] |  15366   6305 |  15545   6526 | 0.42 | 65 158
 5.0    2 |     130     315 |  2.43 [2.43 2.43] |  15388   6328 |  15594   6504 | 0.42 | 65 158
 5.0    4 |     260     630 |  2.42 [2.41 2.44] |  15388   6337 |  15659   6540 | 0.42 | 65 158
 5.0    8 |     518    1256 |  2.42 [2.42 2.44] |  15441   6357 |  15735   6579 | 0.42 | 65 157
 5.0   16 |    1032    2494 |  2.41 [2.40 2.42] |  15474   6398 |  15738   6648 | 0.42 | 65 157
 5.0   32 |    2064    4938 |  2.39 [2.39 2.41] |  15509   6452 |  16054   7013 | 0.44 | 65 154
 5.0   64 |    4117    8632 |  2.09 [2.05 2.12] |  15481   6664 |  16856  13785 | 0.82 | 64 152
 5.0  128 |    8130   12267 |  1.50 [1.45 1.52] |  15397  10953 |  19245  16571 | 0.86 | 64 147
 5.0  256 |   14762   18594 |  1.26 [1.24 1.27] |  16767  12901 |  29684  25221 | 0.85 | 75 139
10.0    1 |      49      88 |  1.80 [1.79 1.81] |  20381  11320 |  20675  11487 | 0.56 | 49 88
10.0    2 |      98     176 |  1.80 [1.79 1.80] |  20384  11346 |  20590  11517 | 0.56 | 49 88
10.0    4 |     196     352 |  1.80 [1.79 1.80] |  20412  11360 |  20680  11539 | 0.56 | 49 88
10.0    8 |     391     703 |  1.80 [1.79 1.80] |  20447  11372 |  20664  11602 | 0.56 | 49 88
10.0   16 |     781    1391 |  1.78 [1.76 1.79] |  20475  11416 |  20707  11819 | 0.57 | 49 88
10.0   32 |    1557    2785 |  1.79 [1.77 1.80] |  20538  11447 |  21080  12015 | 0.57 | 49 87
10.0   64 |    3111    4862 |  1.57 [1.55 1.59] |  20514  11695 |  21923  23828 | 1.09 | 49 86
10.0  128 |    6184    6957 |  1.13 [1.12 1.14] |  20384  21046 |  24210  26563 | 1.10 | 48 85
10.0  256 |   10702   11506 |  1.07 [1.06 1.08] |  21862  22183 |  39302  32189 | 0.82 | 54 83

PASS 1 p50, 1 writer, +0 us: 0.116 (<= 0.50)
PASS 1 p50, 1 writer, +500 us: 0.162 (<= 0.50)
PASS 1 p50, 1 writer, +2000 us: 0.267 (<= 0.50)
PASS 2 commits/s, worst cell (500, 256): 1.001 (>= 0.95, kill < 0.90)
PASS 3 p99, worst cell up to 64 writers (10000, 64): 1.087 (<= 1.10)
PASS 4 idle CPU, 1 database: B 0.45% (<= 1.0%), A 0.11%
idle CPU, 50 databases: B 12.6%, A 4.1%
```

**First assay:**

```
delay_ms writers |  commits/s A      E      B      S | E/A med [min max]   E/B  E/S | p50 us A      E      B      S | p99 E/A | fsync/commit A E
      0       1  |      98    9802     838   11955 | 100.02 [97.75 112.82] 11.68  0.84 |   10217      93    1182      75 |  0.02 | 1.000 1.000
      0       4  |     390   24420    3306   11564 |  62.57 [57.20 66.12]  7.40  2.02 |   10249     170    1198      80 |  0.03 | 0.250 0.389
      0      16  |    1548   50433   12491   11373 |  32.60 [31.67 33.31]  4.02  4.40 |   10335     304    1266      81 |  0.06 | 0.062 0.108
      0      64  |    6122   44688   40680   10465 |   7.30 [7.09 7.48]  1.10  4.27 |   10392    1136    1451    6102 |  0.45 | 0.016 0.146
      0     256  |   19598   19784   19906    9899 |   1.01 [1.00 1.03]  0.99  2.00 |   11319    7875    8216   25598 |  1.64 | 0.005 0.532
      2       1  |      81     446     307     456 |   5.49 [5.44 5.54]  1.45  0.98 |   12319    2231    3259    2186 |  0.19 | 1.000 1.000
      2       4  |     323    1002    1217     455 |   3.10 [2.98 3.12]  0.82  2.22 |   12366    4405    3282    2198 |  0.37 | 0.250 0.448
      2      16  |    1288    4030    4761     451 |   3.13 [3.09 3.17]  0.85  8.96 |   12417    4552    3356    2206 |  0.38 | 0.062 0.107
      2      64  |    5117   13453   16518     448 |   2.63 [2.62 2.65]  0.81 29.95 |   12463    4811    3568    2220 |  0.45 | 0.016 0.030
      2     256  |   19264   19328   19103     446 |   1.00 [0.99 1.02]  1.01 43.28 |   12535   10312   10404  572043 |  1.41 | 0.005 0.020
     10       1  |      49      97      88      97 |   1.98 [1.97 1.98]  1.10  0.99 |   20405   10332   11340   10259 |  0.51 | 1.000 1.000
     10       4  |     196     199     352      97 |   1.02 [1.01 1.02]  0.57  2.04 |   20415   20555   11363   10273 |  1.01 | 0.250 0.488
     10      16  |     782     836    1397      97 |   1.07 [1.06 1.11]  0.60  8.62 |   20458   20715   11421   10287 |  1.01 | 0.062 0.115
     10      64  |    3113    3153    4899      97 |   1.01 [1.01 1.03]  0.64 32.44 |   20514   20949   11674   10341 |  1.02 | 0.016 0.030
     10     256  |   10782   11549   11492      97 |   1.07 [1.06 1.07]  1.00 118.94 |   21823   21698   22200 2070052 |  0.83 | 0.005 0.008
     25       1  |      28      39      38      39 |   1.40 [1.39 1.40]  1.04  1.00 |   35413   25390   26367   25333 |  0.72 | 1.000 1.000
     25       4  |     113      78     152      40 |   0.69 [0.69 0.70]  0.52  1.98 |   35448   50638   26384   25315 |  1.43 | 0.250 0.504
     25      16  |     451     336     595      40 |   0.75 [0.74 0.79]  0.57  8.51 |   35465   50761   26460   25332 |  1.43 | 0.062 0.117
     25      64  |    1795    1291    2102      39 |   0.72 [0.71 0.73]  0.62 32.69 |   35587   51148   26764 1570708 |  1.42 | 0.016 0.030
     25     256  |    5863    4824    5064      39 |   0.83 [0.82 0.83]  0.95 122.63 |   36960   51786   52478 4007100 |  0.93 | 0.005 0.008

PASS   0.009  1 latency, 1 writer, native: E/A p50 <= 0.50
PASS   0.181  1 latency, 1 writer, +2 ms: E/A p50 <= 0.50
PASS   0.997  2 throughput, worst cell (2000, 256): E/A >= 0.95 (kill < 0.90)
MISS   1.635  3 tail, worst cell (0, 256): E/A p99 <= 1.10
MISS   0.566  4 worst cell (10000, 4): E/B >= 0.95
PASS   0.079  4 latency, 1 writer, native: E/B p50 <= 0.80
MISS   0.842  4 1 writer, native: E/S >= 0.90
PASS   0.981  4 1 writer, +2 ms: E/S >= 0.90
PASS  29.954  4 64 writers, +2 ms: E/S >= 2

paced 500 commits/s, 16 writers, +2 ms: arm, p50 us, p99 us, WAL fsyncs/s
  A 8653 14684 81
  E 3402 4525 452
  B 3974 5608 304
  S 47894 361730 447
```

- **Why E misses:** with a slow fsync, writers split into two groups that take turns, so each commit waits for two fsyncs. The 1 ms pause after a flush lets all writers join one group. At +10 ms and 4 writers, E reached 0.57x of B. At 256 writers on the native disk, E's p99 was 1.64x of A's.
- **Where E wins:** one writer on a fast disk, 93 µs against 1,182 µs. A flusher that skips the wait only when nobody else is committing could give both. That is a design change and a new question.
- **`Synchronous` is not a better default:** it is fastest for one writer, but on a +2 ms disk it stays near 450 commits/s at any writer count.
- **Power loss:** E lost 0 acknowledged commits in 20 trials, A 0 in 5, B 0 in 20. The check catches losses: `Async` lost every acknowledged commit in all 10 trials.

**MCP `create_node` over stdio, 300 calls, informational:**

```
disk +0 us  A  p50 10.20 ms  p99 10.48 ms
disk +0 us  B  p50 1.17 ms  p99 1.38 ms
disk +0 us  E  p50 0.19 ms  p99 0.33 ms
disk +2000 us  A  p50 12.31 ms  p99 12.59 ms
disk +2000 us  B  p50 3.28 ms  p99 3.49 ms
disk +2000 us  E  p50 2.36 ms  p99 2.56 ms
```

## 💰 Cost to productionize

One small PR:
- Change the constant in `durable_config_for_data_dir`. The library already disagrees with itself: `WalConfig::default()` uses `group_commit_default()`, which is **2 ms**, so a config file with no durability setting commits faster than no config file. Point all of them at one constant, with `GroupCommitConfig::default` and the config in `src/db/backup.rs`. I measured 1 ms, not 2 ms.
- Correct the docs that promise "~100K+/sec" for `GroupCommit` (README, `docs/WAL.md`, `docs/CONFIGURATION.md`, `docs/guides/PERSISTENCE.md`). The best cell of any grouped arm here was about 50,000/s, at 16 writers; the shipped default peaked near 19,600/s, at 256.
- A CHANGELOG entry that names the costs above. A config file that sets `max_delay_ms` keeps its value.

Gates: Bolt reruns the 1-writer and 64-writer cells on the change. CI must pass on Windows and macOS (stub 6). Keystone, Warden and Ballast have nothing to check: no new structure, trust boundary or dependency.

## 🔬 Reproduce

```bash
git checkout claude/project-thread-52mfpc
cd prospect/2026-12-28-group-commit-default
gcc -O2 -shared -fPIC -o shim/shim.so shim/shim.c -ldl
(cd harness && cargo build --release)
export PROSPECT_BIN=$PWD/harness/target/release/prospect-group-commit
rm runs.tsv runs-2.tsv idle.tsv        # the scripts refuse to overwrite a run
python3 run.py && python3 verdict.py                  # first assay, about 13 minutes
python3 run.py second && python3 verdict2.py          # second assay, about 13 minutes
python3 crash.py && python3 crash.py second
```

`mcp_latency.py` needs `cargo build --release --features mcp-server --bin aletheia-mcp`, and its path in `PROSPECT_MCP`.
