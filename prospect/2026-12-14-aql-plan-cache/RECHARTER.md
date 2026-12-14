# Re-charter 1 (2026-12-14), committed before any instruction-count measurement

Wall-time run 1 (`runs.tsv`, `run.log`) failed the pre-registered validity
check: control CV > 10% in 5 of 6 classes. Per the pre-registration the
wall-time verdict is **undetermined** and the assay re-charters with
instruction counts. Wall-time numbers stay in the report as a variance result
only; they do not carry the verdict.

Unchanged: question, decision, decider, arms C/P/PP, statement classes,
fixture, 200 statements per class, digests must match, the thresholds
(M >= 20% pursue line, K >= 10% MCP line, kill if M < 20%, shape note 0.8*M).

Changed (measurement only):

- Metric: instructions (Ir) under `valgrind --tool=callgrind`, collected only
  inside one `#[inline(never)] fn measured_*` per arm (`--toggle-collect`).
  One process per (class, arm): `PROSPECT_CLASS`, `PROSPECT_ARM`.
- Runs: 2 per (class, arm). Callgrind is near-deterministic; the two runs
  report its residual variance. Value = mean of the 2.
- MCP arm: `--toggle-collect` does not follow the default config's timeout
  worker thread, so the MCP arm runs with `QueryLimitsConfig::disabled()`
  (inline dispatch, no thread). That is the cheapest MCP path, so it gives an
  **upper bound** on K: a K below 10% here is below 10% on the shipped path too.
  A K at or above 10% would need the shipped path measured before a pursue.
- Validity: the two runs of each control differ by <= 2%, else undetermined.
