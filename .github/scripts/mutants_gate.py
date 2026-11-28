#!/usr/bin/env python3
"""Mutation-score gate for cargo-mutants output.

Subcommands:
  gate       Enforce the PR-diff mutation-score threshold against one
             mutants.out directory (--mutants-out), or against the sum of a
             sharded PR run (--shards-dir, --expected-shards). Exit 0 = pass,
             2 = score below threshold, 1 = infrastructure error (bad config,
             unreadable output dir, a missing or empty shard).
  summarize  Aggregate several weekly shard artifacts (each containing a
             mutants.out) into a combined, informational project score.
             Writes score.json and combined-missed.txt into the shards dir.
             Never exits 2; infrastructure error = 1.

Score formula (see TESTING.md "Mutation Testing"):
    score = (caught + timeout) / (caught + timeout + missed) * 100
Timeouts count as caught: the mutant made the test suite hang, i.e. it was
detected. Unviable mutants (failed to compile) are excluded entirely.

Configuration lives in .github/mutants-gate.toml (threshold, min_mutants).
Python 3.11+ standard library only (tomllib).
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import tomllib
from dataclasses import dataclass
from pathlib import Path

EXIT_PASS = 0
EXIT_INFRA = 1
EXIT_GATE_FAIL = 2

OUTCOME_FILES = ("caught.txt", "missed.txt", "timeout.txt", "unviable.txt")

CONFIG_KEYS = {"threshold", "min_mutants"}

# GitHub silently drops step summaries larger than 1 MiB; cap the rendered
# missed-mutant list and point at the uploaded artifact for the rest.
MAX_MISSED_LINES = 200


class InfraError(Exception):
    """Configuration or environment problem — not a gate verdict."""


@dataclass
class Counts:
    caught: int = 0
    missed: int = 0
    timeout: int = 0
    unviable: int = 0
    missed_lines: tuple[str, ...] = ()

    @property
    def viable(self) -> int:
        return self.caught + self.timeout + self.missed

    @property
    def detected(self) -> int:
        return self.caught + self.timeout

    def score(self) -> float | None:
        """Mutation score in percent, FOR DISPLAY ONLY (float division).

        Never compare this against the threshold — 29/50*100 is
        57.99999999999999 in floats and would fail a 58.0 threshold it
        actually meets. Use meets() for the verdict.
        """
        if self.viable == 0:
            return None
        return self.detected / self.viable * 100.0

    def meets(self, threshold: float) -> bool:
        """Exact threshold comparison without division.

        detected/viable*100 >= threshold  <=>  detected*100 >= threshold*viable
        (viable > 0; one float multiplication of exact integers is exact for
        all realistic counts, unlike the divided form).
        """
        return self.detected * 100 >= threshold * self.viable

    def add(self, other: "Counts") -> None:
        self.caught += other.caught
        self.missed += other.missed
        self.timeout += other.timeout
        self.unviable += other.unviable
        self.missed_lines = self.missed_lines + other.missed_lines


def load_config(path: Path) -> dict:
    try:
        with open(path, "rb") as f:
            raw = tomllib.load(f)
    except OSError as e:
        raise InfraError(f"cannot read gate config {path}: {e}") from e
    except tomllib.TOMLDecodeError as e:
        raise InfraError(f"malformed gate config {path}: {e}") from e

    unknown = sorted(set(raw) - CONFIG_KEYS)
    if unknown:
        raise InfraError(
            f"gate config {path}: unknown key(s) {', '.join(unknown)} "
            f"(allowed: {', '.join(sorted(CONFIG_KEYS))}) — check for typos"
        )

    threshold = raw.get("threshold")
    min_mutants = raw.get("min_mutants")
    if not isinstance(threshold, (int, float)) or isinstance(threshold, bool):
        raise InfraError(f"gate config {path}: 'threshold' must be a number, got {threshold!r}")
    if not isinstance(min_mutants, int) or isinstance(min_mutants, bool):
        raise InfraError(f"gate config {path}: 'min_mutants' must be an integer, got {min_mutants!r}")
    if not 0.0 <= float(threshold) <= 100.0:
        raise InfraError(f"gate config {path}: 'threshold' must be within [0, 100], got {threshold}")
    if min_mutants < 0:
        raise InfraError(f"gate config {path}: 'min_mutants' must be >= 0, got {min_mutants}")
    return {"threshold": float(threshold), "min_mutants": min_mutants}


def read_lines(path: Path) -> list[str]:
    try:
        return [ln for ln in path.read_text(encoding="utf-8", errors="replace").splitlines() if ln.strip()]
    except OSError as e:
        raise InfraError(f"cannot read {path}: {e}") from e


def read_counts(mutants_out: Path) -> Counts:
    """Read outcome counts from a mutants.out directory.

    A missing outcome file counts as 0, but only if the directory exists and
    contains at least one of the four outcome files — otherwise this is an
    infrastructure error (the run didn't produce usable output).
    """
    if not mutants_out.is_dir():
        raise InfraError(f"mutants output directory not found: {mutants_out}")
    present = [name for name in OUTCOME_FILES if (mutants_out / name).is_file()]
    if not present:
        raise InfraError(
            f"{mutants_out} exists but contains none of {', '.join(OUTCOME_FILES)}; "
            "the cargo-mutants run did not produce usable output"
        )

    def count(name: str) -> int:
        p = mutants_out / name
        return len(read_lines(p)) if p.is_file() else 0

    missed_path = mutants_out / "missed.txt"
    missed_lines = tuple(read_lines(missed_path)) if missed_path.is_file() else ()
    return Counts(
        caught=count("caught.txt"),
        missed=len(missed_lines),
        timeout=count("timeout.txt"),
        unviable=count("unviable.txt"),
        missed_lines=missed_lines,
    )


def emit(markdown: str) -> None:
    """Print markdown to stdout and append it to $GITHUB_STEP_SUMMARY if set."""
    print(markdown)
    summary_path = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary_path:
        try:
            with open(summary_path, "a", encoding="utf-8") as f:
                f.write(markdown + "\n")
        except OSError as e:
            print(f"warning: could not write GITHUB_STEP_SUMMARY: {e}", file=sys.stderr)


def fmt_score(score: float | None, threshold: float | None = None) -> str:
    """Format a score for display.

    When the score sits within 0.05 of the threshold, use 2 decimals so the
    message never reads like the nonsensical "58.0% < 58.0%".
    """
    if score is None:
        return "n/a"
    if threshold is not None and abs(score - threshold) < 0.05:
        return f"{score:.2f}%"
    return f"{score:.1f}%"


def fmt_threshold(threshold: float, score: float | None) -> str:
    if score is not None and abs(score - threshold) < 0.05:
        return f"{threshold:.2f}%"
    return f"{threshold:.1f}%"


def missed_details(missed_lines: tuple[str, ...]) -> str:
    if not missed_lines:
        return ""
    shown = missed_lines[:MAX_MISSED_LINES]
    body = "\n".join(shown)
    hidden = len(missed_lines) - len(shown)
    if hidden > 0:
        body += f"\n… and {hidden} more — see the mutants artifact"
    return (
        "\n<details><summary>Missed mutants "
        f"({len(missed_lines)})</summary>\n\n```\n{body}\n```\n</details>\n"
    )


def read_shard_counts(shards_dir: Path, expected: int | None) -> Counts:
    """Sum the outcome counts of every PR-diff shard artifact.

    Every expected shard must hold usable output. A missing or empty shard
    means part of the diff was never tested, so it is an infrastructure
    error, never a smaller sample.
    """
    shard_outputs, skipped = find_shard_outputs(shards_dir)
    if skipped:
        raise InfraError(
            "shard artifacts without mutants output: " + ", ".join(skipped)
        )
    if expected is not None and len(shard_outputs) != expected:
        raise InfraError(
            f"found {len(shard_outputs)} shard artifacts, expected {expected}: "
            + ", ".join(shard_outputs)
        )
    total = Counts()
    for out_dir in shard_outputs.values():
        total.add(read_counts(out_dir))
    return total


def cmd_gate(args: argparse.Namespace) -> int:
    config = load_config(Path(args.config))
    threshold: float = config["threshold"]
    min_mutants: int = config["min_mutants"]

    if (args.mutants_out is None) == (args.shards_dir is None):
        raise InfraError("gate needs exactly one of --mutants-out or --shards-dir")
    if args.shards_dir is not None:
        counts = read_shard_counts(Path(args.shards_dir), args.expected_shards)
        return report_gate(counts, threshold, min_mutants)
    if args.expected_shards is not None:
        raise InfraError("--expected-shards needs --shards-dir")

    mutants_out = Path(args.mutants_out)
    if not mutants_out.exists() and args.allow_missing:
        # Only a truly ABSENT path counts as "no mutants in diff"; a file
        # sitting where the directory should be is an infrastructure problem
        # and falls through to read_counts, which rejects non-directories.
        emit(
            "## Mutation-score gate: PASS\n\n"
            "No mutants output directory was produced — no mutants in diff.\n"
        )
        return EXIT_PASS

    return report_gate(read_counts(mutants_out), threshold, min_mutants)


def report_gate(counts: Counts, threshold: float, min_mutants: int) -> int:
    """Render the gate verdict for `counts` and return its exit code."""
    score = counts.score()
    score_s = fmt_score(score, threshold)
    threshold_s = fmt_threshold(threshold, score)

    if counts.viable == 0:
        verdict, reason, code = "PASS", "no mutants in diff", EXIT_PASS
    elif counts.viable < min_mutants:
        verdict, code = "PASS", EXIT_PASS
        reason = (
            f"only {counts.viable} viable mutants (< min_mutants = {min_mutants}); "
            "sample too small to enforce — reported for information only"
        )
    elif counts.meets(threshold):
        verdict, code = "PASS", EXIT_PASS
        reason = f"score {score_s} >= threshold {threshold_s}"
    else:
        verdict, code = "FAIL", EXIT_GATE_FAIL
        reason = f"score {score_s} < threshold {threshold_s}"

    lines = [
        f"## Mutation-score gate: {verdict}",
        "",
        f"{reason}",
        "",
        "| Metric | Value |",
        "|---|---|",
        f"| Caught | {counts.caught} |",
        f"| Timeout (counted as caught) | {counts.timeout} |",
        f"| Missed | {counts.missed} |",
        f"| Unviable (excluded) | {counts.unviable} |",
        f"| Viable total | {counts.viable} |",
        f"| Score | {score_s} |",
        f"| Threshold | {threshold_s} |",
        f"| min_mutants floor | {min_mutants} |",
        missed_details(counts.missed_lines),
    ]
    emit("\n".join(lines))
    return code


def find_shard_outputs(shards_dir: Path) -> tuple[dict[str, Path], list[str]]:
    """Map shard-artifact name -> mutants.out-style directory.

    Each immediate subdirectory of shards_dir is one downloaded artifact.
    Outcome files may sit at the artifact root or under a nested mutants.out/.
    Returns (found, skipped) where skipped lists subdirectories that contain
    no outcome files at all (e.g. an empty artifact from a crashed job) —
    these must be surfaced to the caller, never silently dropped.

    Exception: when a download pattern matches exactly ONE artifact,
    actions/download-artifact (v5+) extracts it straight into shards_dir with
    no per-artifact subdirectory. Outcome files at shards_dir's own root (or
    its mutants.out/) are therefore that single artifact. Its log/ and diff/
    subdirectories are cargo-mutants output, not artifacts, so they must not
    be scanned (they would be reported as empty shards). It counts as one
    shard, so --expected-shards still catches a missing second shard.
    """
    if not shards_dir.is_dir():
        raise InfraError(f"shards directory not found: {shards_dir}")
    for candidate in (shards_dir, shards_dir / "mutants.out"):
        if candidate.is_dir() and any((candidate / n).is_file() for n in OUTCOME_FILES):
            return {shards_dir.name: candidate}, []
    found: dict[str, Path] = {}
    skipped: list[str] = []
    for sub in sorted(p for p in shards_dir.iterdir() if p.is_dir()):
        for candidate in (sub, sub / "mutants.out"):
            if candidate.is_dir() and any((candidate / n).is_file() for n in OUTCOME_FILES):
                found[sub.name] = candidate
                break
        else:
            skipped.append(sub.name)
    if not found:
        raise InfraError(
            f"no shard artifacts with mutants output found under {shards_dir}"
        )
    return found, skipped


def cmd_summarize(args: argparse.Namespace) -> int:
    config = load_config(Path(args.config))
    threshold: float = config["threshold"]
    shards_dir = Path(args.shards_dir)

    shard_outputs, skipped = find_shard_outputs(shards_dir)
    total = Counts()
    rows = []
    for name, out_dir in shard_outputs.items():
        c = read_counts(out_dir)
        total.add(c)
        rows.append(
            f"| {name} | {c.caught} | {c.timeout} | {c.missed} | {c.unviable} | {fmt_score(c.score())} |"
        )

    score = total.score()
    week = args.week  # pinned once by the workflow's setup job; may be None locally
    expected = args.expected_shards
    partial = bool(skipped) or (expected is not None and len(shard_outputs) < expected)

    score_json = {
        "week": week,
        "shards": len(shard_outputs),
        "expected_shards": expected,
        "partial": partial,
        "skipped_shards": skipped,
        "caught": total.caught,
        "timeout": total.timeout,
        "missed": total.missed,
        "unviable": total.unviable,
        "viable": total.viable,
        "score": None if score is None else round(score, 2),
        "threshold": threshold,
    }
    try:
        (shards_dir / "score.json").write_text(json.dumps(score_json, indent=2) + "\n")
        (shards_dir / "combined-missed.txt").write_text(
            "".join(line + "\n" for line in total.missed_lines)
        )
    except OSError as e:
        raise InfraError(f"cannot write aggregate outputs into {shards_dir}: {e}") from e

    comparison = (
        "no viable mutants in this sample"
        if score is None
        else f"{fmt_score(score, threshold)} vs PR-gate threshold {fmt_threshold(threshold, score)} "
        + ("(at or above)" if total.meets(threshold) else "(below — informational, does not fail this run)")
    )
    week_label = f"week {week}" if week is not None else "week unknown"
    warnings = []
    if partial:
        found_of = f"{len(shard_outputs)}" + (f" of {expected} expected" if expected is not None else "")
        warnings.append(
            f"> **:warning: PARTIAL result** — only {found_of} shard artifacts held usable output; "
            "the score below underestimates the sample and must not be treated as the weekly estimate."
        )
    if skipped:
        warnings.append(
            "> Skipped shard artifacts with no outcome files: " + ", ".join(skipped)
        )
    lines = [
        f"## Weekly mutation score (rotating sample, {week_label})",
        "",
        *warnings,
        "" if warnings else None,
        f"Combined score across {len(shard_outputs)} shard(s): **{fmt_score(score, threshold)}** — {comparison}",
        "",
        "| Shard | Caught | Timeout | Missed | Unviable | Score |",
        "|---|---|---|---|---|---|",
        *rows,
        f"| **Total** | {total.caught} | {total.timeout} | {total.missed} | {total.unviable} | {fmt_score(score, threshold)} |",
        missed_details(total.missed_lines),
    ]
    emit("\n".join(line for line in lines if line is not None))
    return EXIT_PASS


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_gate = sub.add_parser("gate", help="enforce PR-diff mutation-score threshold")
    p_gate.add_argument("--mutants-out", help="path to one mutants.out directory")
    p_gate.add_argument(
        "--shards-dir",
        help="directory of downloaded PR-diff shard artifacts; the gate uses their sum",
    )
    p_gate.add_argument(
        "--expected-shards",
        type=int,
        default=None,
        help="with --shards-dir: the exact number of shard artifacts that must be present",
    )
    p_gate.add_argument("--config", required=True, help="path to mutants-gate.toml")
    p_gate.add_argument(
        "--allow-missing",
        action="store_true",
        help="treat a missing mutants.out directory as zero mutants (empty diff) "
        "instead of an infrastructure error",
    )
    p_gate.set_defaults(func=cmd_gate)

    p_sum = sub.add_parser("summarize", help="aggregate weekly shard artifacts (informational)")
    p_sum.add_argument("--shards-dir", required=True, help="directory of downloaded shard artifacts")
    p_sum.add_argument("--config", required=True, help="path to mutants-gate.toml")
    p_sum.add_argument(
        "--week",
        type=int,
        default=None,
        help="epoch-week number pinned by the workflow's setup job "
        "(recorded verbatim in score.json; never derived from the current time)",
    )
    p_sum.add_argument(
        "--expected-shards",
        type=int,
        default=None,
        help="number of shard artifacts expected this run; fewer usable ones "
        "marks the published summary and score.json as partial",
    )
    p_sum.set_defaults(func=cmd_summarize)

    args = parser.parse_args(argv)
    try:
        return args.func(args)
    except InfraError as e:
        print(f"error: {e}", file=sys.stderr)
        return EXIT_INFRA


if __name__ == "__main__":
    sys.exit(main())
