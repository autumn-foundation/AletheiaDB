#!/usr/bin/env python3
"""Audit the `target` build cache of recent CI runs.

For each job of the last N successful pull-request runs of a workflow, print
whether the `target` cache was restored (and from which key), what the save
step did (saved, already present, refused), the saved size, how long the
post-job save took, and how many crates the job compiled. A restore that is
followed by a full rebuild is a hit that bought nothing.

Needs an authenticated `gh` CLI. Read-only: it only calls `gh api` GETs.

    python3 scripts/ci_cache_audit.py --runs 6
    just ci-cache-audit 6
"""

from __future__ import annotations

import argparse
import json
import re
import statistics
import subprocess
import sys
from collections import defaultdict
from datetime import datetime

ANSI = re.compile(r"\x1b\[[0-9;]*m")
RESTORED = re.compile(r"Cache restored from key: (\S*target\S*|\S*cargo-build\S*)")
MISSED = re.compile(r"Cache not found for input keys: ([^,\s]*(?:target|cargo-build)[^,\s]*)")
SAVED = re.compile(r"Cache saved with key: (\S*(?:target|cargo-build)\S*)")
PRESENT = re.compile(r"Cache hit occurred on the primary key (\S*(?:target|cargo-build)\S*)")
REFUSED = re.compile(r"Unable to reserve cache with key (\S*(?:target|cargo-build)\S*)")
SENT = re.compile(r"Sent (\d+) of (\d+)")
COMPILING = re.compile(r"^\S+\s+Compiling ", re.M)


def gh(path: str, raw: bool = False):
    out = subprocess.run(
        ["gh", "api", path], capture_output=True, text=True, check=False
    )
    if out.returncode != 0:
        return None
    return out.stdout if raw else json.loads(out.stdout)


def seconds(step: dict) -> float:
    a, b = step.get("started_at"), step.get("completed_at")
    if not a or not b:
        return 0.0
    fmt = "%Y-%m-%dT%H:%M:%SZ"
    return (datetime.strptime(b, fmt) - datetime.strptime(a, fmt)).total_seconds()


def audit_job(repo: str, job: dict) -> dict:
    log = gh(f"repos/{repo}/actions/jobs/{job['id']}/logs", raw=True) or ""
    log = ANSI.sub("", log)
    restore = "-"
    if m := RESTORED.search(log):
        restore = "HIT " + m.group(1)
    elif m := MISSED.search(log):
        restore = "MISS"
    save, size = "-", ""
    if m := SAVED.search(log):
        save = "saved"
        sent = [int(x) for _, x in SENT.findall(log[: m.start()])]
        if sent:
            size = f"{sent[-1] / 1e9:.1f}GB"
    elif PRESENT.search(log):
        save = "present"
    elif REFUSED.search(log):
        save = "refused"
    post = sum(seconds(s) for s in job["steps"] if s["name"] == "Post Cache cargo build")
    return {
        "name": job["name"],
        "restore": restore,
        "save": save,
        "size": size,
        "post_min": post / 60,
        "compiling": len(COMPILING.findall(log)),
        "job_min": seconds(job) / 60,
    }


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--repo", default="autumn-foundation/AletheiaDB")
    ap.add_argument("--workflow", default="ci.yml")
    ap.add_argument("--runs", type=int, default=6)
    ap.add_argument("--branch", default="", help="only runs of this head branch")
    args = ap.parse_args()

    q = f"repos/{args.repo}/actions/workflows/{args.workflow}/runs?per_page=50&status=success"
    if args.branch:
        q += f"&branch={args.branch}"
    runs = gh(q)
    if runs is None:
        print("gh api failed; is gh authenticated?", file=sys.stderr)
        return 1
    picked = [r for r in runs["workflow_runs"] if args.branch or r["event"] == "pull_request"]
    rows = []
    for run in picked[: args.runs]:
        jobs = gh(f"repos/{args.repo}/actions/runs/{run['id']}/jobs?per_page=100") or {"jobs": []}
        for job in jobs["jobs"]:
            if job.get("conclusion") != "success":
                continue
            row = audit_job(args.repo, job)
            row["run"] = run["id"]
            rows.append(row)
            print(
                f"{run['id']}  {row['name']:48.48s} {row['restore'][:48]:48s} "
                f"save={row['save']:8s}{row['size']:>7s} post={row['post_min']:5.1f}m "
                f"compiling={row['compiling']:4d} job={row['job_min']:5.1f}m"
            )

    print("\nper job (median over runs):")
    by = defaultdict(list)
    for r in rows:
        by[r["name"]].append(r)
    for name, rs in sorted(by.items(), key=lambda kv: -statistics.median(x["job_min"] for x in kv[1])):
        hits = sum(r["restore"].startswith("HIT") for r in rs)
        print(
            f"  {name:48.48s} n={len(rs)} hits={hits} "
            f"job={statistics.median(r['job_min'] for r in rs):5.1f}m "
            f"post-save={statistics.median(r['post_min'] for r in rs):4.1f}m "
            f"compiling={statistics.median(r['compiling'] for r in rs):5.0f}"
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
