# Re-charter: is a 1 ms timer a better default than 10 ms?

Date: 2026-12-28, same session and time box. Committed before any measurement below.

## Why

The first assay ends **undetermined** for arm E (wake on every commit): criteria 3 (p99 1.64x at 256
writers, native) and 4 (0.57x of arm B's throughput at +10 ms) miss, and nothing kills. The boring
alternative, B = `GroupCommit { 1, 200 }`, beat both A and E in most cells. It had no line of its own,
so that is a lead, not a verdict. This is a new question on fresh data.

**What I had already seen when I set these lines** (B/A, first data): throughput 8.6x to 6.7x native,
3.8x to 3.2x at +2 ms, 1.8x to 1.6x at +10 ms for 1 to 64 writers, and 0.99x to 1.07x at 256. p99 at most
1.09x up to 64 writers, but **1.29x (native) and 1.51x (+2 ms) at 256 writers**. So the p99 line below is
gated to 64 writers, and 256 is a cost I already know, not something this run can clear. Not seen yet:
idle cost, 2, 8, 32 and 128 writers, +0.5 and +5 ms, and power loss under B.

## Question and decision

Does `max_delay_ms: 1` in place of 10 (one constant in `durable_config_for_data_dir`) make commits faster
from 1 to 64 writers on disks with fsync up to 10 ms, at an idle cost that does not matter?
Decider: Mark. Yes: a small change to the default. No: the default stays, with the reason on record.

## Lines (fixed now)

Fresh runs only, arms A and B. Writers 1, 2, 4, 8, 16, 32, 64, 128, 256; fsync native, +0.5, +2, +5, +10 ms; 5
rounds, 1.2 s per cell, arm order alternates.

1. 1-writer median latency B/A <= 0.50 at native, +0.5 and +2 ms.
2. Commits/s B/A >= 0.95 in **every** cell, 128 and 256 writers included. Kill if any is < 0.90.
3. p99 B/A <= 1.10 in every cell up to 64 writers. At 128 and 256: reported as the cost.
4. Idle CPU of one open database under B <= 1.0% of one core (median of 5 runs of 5 s). The flusher
   wakes 1,000 times a second instead of 100. 50 idle databases in one process (one per tenant): reported.
5. No acknowledged commit missing in 20 simulated power losses under B.

Pursue if all hold. Kill if 1, 4 or 5 fails, or a cell in 2 is < 0.90. Otherwise undetermined.

Informational: MCP `create_node` over stdio, release binary, arms A, B and E.
