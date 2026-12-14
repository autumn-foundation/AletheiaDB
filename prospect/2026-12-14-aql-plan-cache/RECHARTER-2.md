# Re-charter 2 (2026-12-14), committed after callgrind run set 1 and before any further measurement

Disclosure: this re-charter is written after seeing callgrind run set 1
(`callgrind.tsv`, `callgrind-analysis.md`): median M = 27.4%, K upper bound
= 12.5%, but 2 of 6 controls (cur_1hop 3.9%, asof_1hop 2.4%) broke the
re-charter-1 validity line (two runs within 2%). Per re-charter 1 that set is
**undetermined**. The verdict lines do not move (M 20%, K 10%). The new rules
below are stricter than a median, so they cannot turn that miss into a pass
by averaging.

## A. Instruction counts (M), 5 fresh runs per (class, arm)

- Same binary, same per-arm `--toggle-collect`, 5 runs. Set 1 is not reused.
- M_worst = median over classes of 1 - max(PP runs) / min(C runs).
- M_best  = median over classes of 1 - min(PP runs) / max(C runs).
- M_mid   = median over classes of 1 - median(PP) / median(C) (reported).

## B. Shipped MCP path (K), wall time, default `QueryLimitsConfig`

Re-charter 1 measured only an inline-MCP upper bound; the pre-registration
requires the shipped path before any pursue.
- Wall-time loop as in run 1, but every class's 200 statements repeat 10
  times per arm per run (2000 statements), 7 runs, arms interleaved as before.
  MCP uses `AletheiaMcpServer::new` (default limits, timeout worker thread).
- K_ship = median over classes of (median t_C - median t_PP) / median t_MCP.
- Validity: CV of t_C and of t_MCP <= 10% per class; two or more classes over
  it make K_ship undetermined.

## Verdict rule

- **Kill:** M_best < 20%.
- **Undetermined:** M_worst < 20% <= M_best, or K_ship undetermined while M_worst >= 20%.
- **Pursue:** M_worst >= 20% and K_ship >= 10%.
- **Pursue-embedded-only:** M_worst >= 20% and K_ship < 10%.
- Shape note unchanged (median save P >= 0.8 * M_mid).
