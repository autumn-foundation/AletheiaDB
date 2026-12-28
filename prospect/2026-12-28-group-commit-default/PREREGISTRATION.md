# ⛏️ Prospect assay pre-registration: does the default group commit need its 10 ms wait?

Date: 2026-12-28. Base: trunk 423847c (v0.6.0 + 5). Branch `claude/project-thread-52mfpc`
(apparatus, NON-PRODUCTION, never merges). Committed before any apparatus code or measurement.

## Question (falsifiable)

The shipped default (`durable_config_for_data_dir`, `src/config.rs`) is
`GroupCommit { max_delay_ms: 10, max_batch_size: 200 }`. Every commit registers, then waits for a
flusher that wakes on a 10 ms timer or at 200 registered commits. **If the flusher is woken by
every commit instead, does each commit get faster, with no loss of throughput or tail latency at
any writer count from 1 to 256 and any fsync cost up to 10 ms?**

Commits that arrive while one fsync runs still group in the next one, because the fsync runs
outside `commit_membership`. So the 10 ms wait may buy nothing.

It can come back **no**. In a closed loop, eager flushing can split N writers into two cohorts
that each wait up to two fsyncs (cycle 2F), while the timer holds one cohort (cycle 10 ms + F).
On paper the timer wins once F > 10 ms, and ties at F = 10 ms. Cheap fsyncs and many writers can
also lose to the extra wakeups and to contention on `commit_membership`.

## Decision that depends on it

- Decision: the default durability setting. `docs/plans/2026-08-26-multi-reader-multi-writer.md`
  ("The default is still mistuned") says it "should be revisited". Nobody did, and v0.6.0 shipped it.
- Decider: Mark.
- Yes: file a build brief to change the default. No: record that the wait earns its cost, and close
  the plan's open item with these numbers.

## Prior art

- Internal: the August plan measured 743/s for 10 ms against 4,045/s for `Synchronous` at 8 writers,
  and 2,938/s against 4,128/s at 32. It varied only `max_delay_ms` (10, 5, 1), at one fsync cost, and
  reported no latency. It did not test a wake per commit. Assay ledger: no entry on commit latency.
- External: PostgreSQL's `commit_delay` defaults to 0; its docs say group commit still happens then,
  among sessions that wait while another flushes. MySQL's `binlog_group_commit_sync_delay` also
  defaults to 0. This does not settle the question: this flusher is a separate thread with its own
  handoff, membership lock and epoch code.

## Arms

| Arm | Mode | Role |
|---|---|---|
| A | `GroupCommit { 10, 200 }` | control: shipped default |
| E | `GroupCommit { 10, 1 }` | treatment: every registration wakes the flusher |
| B | `GroupCommit { 1, 200 }` | boring alternative: a shorter timer |
| S | `Synchronous` | boring alternative: no grouping |

`max_batch_size` is the wake-up threshold, not a cap on the batch, so E needs no engine change.

## Conditions

- Writers: 1, 4, 16, 64, 256 threads, closed loop, one `create_node` with two integer properties per
  transaction. Fresh database for each cell.
- Fsync cost F: native, +2 ms, +10 ms, added by an `LD_PRELOAD` shim that sleeps in `fdatasync` and
  `fsync`. The sandbox disk is mounted `nobarrier`, so its native fsync is cheaper than a real one.
- +25 ms is measured too, as a stress edge beyond the line. It bounds the claim; it is not gated.
- 5 rounds; each round runs every cell once, arm order rotates by round. 1.5 s per cell. Release
  build, 4 vCPU cloud VM. All cells logged. Metrics: commits/s, p50 and p99 commit latency (pooled
  over rounds for p99), fsyncs/s from the shim.
- Cell ratio = median over rounds of the paired per-round ratio. p99 ratio uses pooled samples.

## Success and kill criteria (fixed now)

Pursue only if **all** hold, over the 15 gated cells (5 writer counts x 3 fsync costs):

1. **Latency:** E's median commit latency with 1 writer is <= 0.50x A's, at native and +2 ms.
2. **Throughput:** E/A commits per second >= 0.95 in every cell. (Key number: the worst cell.)
3. **Tail:** E/A p99 <= 1.10 in every cell.
4. **Beats the boring options:** E >= 0.95x B's commits/s in every cell, and E's 1-writer median
   latency is <= 0.80x B's at native. E >= 0.90x S's commits/s at 1 writer (native, +2 ms), and
   >= 2x S's at 64 writers (+2 ms).
5. **Durability:** in 20 simulated power losses under E (kill the process, cut each WAL segment to its
   last fsynced length, reopen), no acknowledged commit is missing. The check must show losses under
   `Async`, or it proves nothing.

**Kill** if any throughput cell has E/A < 0.90, or criterion 1 or 5 fails.
**Undetermined** if nothing kills but a criterion misses. If only criterion 4 fails, name the winner
among B and S as a result, not as a pursue.

Riskiest assumption, first to run: criterion 2 at +10 ms with 16 to 256 writers.

## Informational, no line

- Fsyncs per commit and per second (cost in disk operations), including a paced load of 500 commits/s
  over 16 writers at +2 ms.
- MCP `create_node` latency over stdio with the shipped binary, A against E, set through the config file.

## Time box and budget

One session, today. No network, no model or embedding spend, synthetic data in temp directories.
One re-run is allowed only for a broken harness, and it is disclosed.

## Containment

Everything is under `prospect/2026-12-28-group-commit-default/`, as a separate crate outside the
workspace. No file in `src/` changes. No pull request.
