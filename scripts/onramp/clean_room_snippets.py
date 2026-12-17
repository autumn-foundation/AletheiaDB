#!/usr/bin/env python3
"""Onramp clean-room harness: compile and run the first-use Rust snippets.

A developer who has read nothing copies the Rust blocks of the first-use docs
into a fresh `cargo new` project, in order, and runs them. This script does the
same thing with malicious literalism and logs every command, deviation, and
failure:

* A block that contains `fn main` is a whole program: it becomes its own binary,
  copied verbatim.
* Every other block is a fragment that continues the page's story. The page's
  fragments are stitched, in order, into one `fn main() -> Result<()>` binary
  (their `use` lines hoisted to the top). That is the only deviation from
  copy-paste, and the log names it.

Each binary is built with `cargo build` in a fresh project outside the repo
that depends on this checkout by path, then run from an empty directory.
Every compiler error is attributed to the doc block whose lines it points at.

Exit status is 0 only when every block compiles, every binary exits 0, and no
binary that exits 0 prints anything to stderr (the docs show no stderr output,
so a reader cannot tell a stray warning from a real fault).

Usage:
    python3 scripts/onramp/clean_room_snippets.py [--work DIR] [--log FILE] [DOC ...]
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass, field
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]

# The first-use journey: README -> quickstart -> getting-started.
DEFAULT_DOCS = [
    "README.md",
    "docs/guides/quickstart.md",
    "docs/guides/getting-started.md",
]

FENCE = re.compile(r"^```(\S*)\s*$")


@dataclass
class Block:
    doc: str
    line: int  # 1-based line of the opening fence
    code: str
    whole_program: bool


@dataclass
class Program:
    name: str
    source: str
    # (first_line, last_line, block) for each block placed in the source, 1-based
    spans: list[tuple[int, int, Block]] = field(default_factory=list)


def extract_blocks(doc: str) -> list[Block]:
    text = (REPO / doc).read_text(encoding="utf-8").splitlines()
    blocks: list[Block] = []
    inside = False
    lang = ""
    start = 0
    body: list[str] = []
    for i, line in enumerate(text, start=1):
        m = FENCE.match(line.strip()) if line.lstrip().startswith("```") else None
        if not inside and m:
            inside, lang, start, body = True, m.group(1), i, []
        elif inside and line.strip() == "```":
            inside = False
            tags = lang.split(",")
            if tags[0] == "rust" and not ({"ignore", "text", "no_compile"} & set(tags)):
                code = "\n".join(body)
                blocks.append(Block(doc, start, code, bool(re.search(r"\bfn main\b", code))))
        elif inside:
            body.append(line)
    return blocks


def slug(doc: str) -> str:
    return re.sub(r"[^a-z0-9]+", "_", Path(doc).stem.lower()).strip("_")


def build_programs(doc: str, blocks: list[Block]) -> list[Program]:
    programs: list[Program] = []
    for b in blocks:
        if b.whole_program:
            p = Program(f"{slug(doc)}_l{b.line}", b.code + "\n")
            p.spans.append((1, b.code.count("\n") + 1, b))
            programs.append(p)

    fragments = [b for b in blocks if not b.whole_program]
    if fragments:
        uses: list[str] = []
        bodies: list[tuple[Block, list[str]]] = []
        for b in fragments:
            lines = []
            for ln in b.code.splitlines():
                if ln.startswith("use ") and ln not in uses:
                    uses.append(ln)
                elif not ln.startswith("use "):
                    lines.append(ln)
            bodies.append((b, lines))
        out = list(uses) + ["", "fn main() -> Result<()> {"]
        p = Program(f"{slug(doc)}_story", "")
        for b, lines in bodies:
            out.append(f"    // ---- {doc}:{b.line} ----")
            first = len(out) + 1
            out.extend("    " + ln if ln else "" for ln in lines)
            p.spans.append((first, len(out), b))
        out += ["    Ok(())", "}", ""]
        p.source = "\n".join(out)
        programs.append(p)
    return programs


def run(cmd: list[str], cwd: Path, log, env=None) -> subprocess.CompletedProcess:
    log.write(f"$ (cd {cwd}) {' '.join(cmd)}\n")
    log.flush()
    t0 = time.monotonic()
    proc = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, env=env)
    log.write(proc.stdout)
    log.write(proc.stderr)
    log.write(f"[exit {proc.returncode} in {time.monotonic() - t0:.1f}s]\n\n")
    log.flush()
    return proc


def attribute(program: Program, line: int) -> Block | None:
    for first, last, b in program.spans:
        if first <= line <= last:
            return b
    return None


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("docs", nargs="*", default=DEFAULT_DOCS)
    ap.add_argument("--work", type=Path, help="work dir (default: fresh temp dir)")
    ap.add_argument("--log", type=Path, help="write the full command log here")
    ap.add_argument("--json", type=Path, help="write the summary as JSON here")
    args = ap.parse_args()

    work = args.work or Path(tempfile.mkdtemp(prefix="onramp-clean-room-"))
    work.mkdir(parents=True, exist_ok=True)
    proj = work / "first-use"
    if proj.exists():
        shutil.rmtree(proj)
    log_path = args.log or work / "clean-room.log"
    log_path.parent.mkdir(parents=True, exist_ok=True)
    log = open(log_path, "w", encoding="utf-8")
    t_start = time.monotonic()

    env = dict(os.environ)
    env.setdefault("CARGO_TARGET_DIR", str(work / "target"))
    env["CARGO_TERM_COLOR"] = "never"

    steps = 0
    run(["cargo", "new", "--quiet", "--bin", "first-use"], work, log, env)
    steps += 1
    # Installation step: `aletheiadb = "0.4"`, pointed at this checkout so the
    # docs are measured against the code they ship with.
    cargo_toml = proj / "Cargo.toml"
    cargo_toml.write_text(
        cargo_toml.read_text()
        + f'aletheiadb = {{ path = "{REPO.as_posix()}" }}\n'
        + "\n[workspace]\n"
    )
    log.write("DEVIATION: dependency is `path = <checkout>` instead of `\"0.4\"` "
              "so the docs are checked against the code they ship with.\n\n")
    steps += 1

    programs: list[Program] = []
    for doc in args.docs:
        blocks = extract_blocks(doc)
        log.write(f"== {doc}: {len(blocks)} rust blocks "
                  f"({sum(b.whole_program for b in blocks)} whole programs) ==\n")
        progs = build_programs(doc, blocks)
        for p in progs:
            if p.name.endswith("_story"):
                log.write(f"DEVIATION: {doc} fragments stitched in page order into "
                          f"bin `{p.name}` inside fn main() -> Result<()>.\n")
        programs.extend(progs)
    log.write("\n")

    (proj / "src" / "bin").mkdir(parents=True, exist_ok=True)
    for p in programs:
        (proj / "src" / "bin" / f"{p.name}.rs").write_text(p.source)

    summary: dict = {"programs": [], "blocks_total": 0, "blocks_broken": 0}
    warnings: list[str] = []
    # Lines a snippet that exits 0 prints to stderr. The docs show no stderr
    # output for any first-use snippet, so a reader who sees one (for example
    # "Warning: Failed to load manifest" on the first open of a new path)
    # cannot tell a false alarm from a real fault. Counted as a failure.
    stray_stderr: list[str] = []
    broken: dict[tuple[str, int], list[str]] = {}
    all_blocks = {(b.doc, b.line): b for p in programs for _, _, b in p.spans}
    summary["blocks_total"] = len(all_blocks)

    for p in programs:
        steps += 1
        proc = run(["cargo", "build", "--quiet", "--message-format=json",
                    "--bin", p.name], proj, log, env)
        errors = []
        for raw in proc.stdout.splitlines():
            try:
                msg = json.loads(raw)
            except json.JSONDecodeError:
                continue
            m = msg.get("message") if msg.get("reason") == "compiler-message" else None
            if not m or m.get("level") not in ("error", "warning"):
                continue
            span = next((s for s in m.get("spans", []) if s.get("is_primary")), None)
            if not span or not span["file_name"].endswith(f"{p.name}.rs"):
                continue
            b = attribute(p, span["line_start"])
            where = f"{b.doc}:{b.line}" if b else f"{p.name}.rs:{span['line_start']}"
            if m["level"] == "warning":
                # Informational: a snippet that calls a deprecated API still
                # works, but teaches the reader the old API. Other warnings
                # (unused variables in a fragment) are expected and ignored.
                if (m.get("code") or {}).get("code") == "deprecated":
                    warnings.append(f"{where}: {m['message']}")
                continue
            errors.append(f"{where}: {m['message']}")
            if b:
                broken.setdefault((b.doc, b.line), []).append(m["message"])
        entry = {"bin": p.name, "compiled": proc.returncode == 0,
                 "compile_errors": errors, "run_exit": None}
        if proc.returncode == 0:
            steps += 1
            rundir = work / f"run-{p.name}"
            shutil.rmtree(rundir, ignore_errors=True)
            rundir.mkdir()
            exe = Path(env["CARGO_TARGET_DIR"]) / "debug" / p.name
            r = run([str(exe)], rundir, log, env)
            entry["run_exit"] = r.returncode
            if r.returncode != 0:
                tail = (r.stderr.strip().splitlines() or ["(no stderr)"])[-1]
                entry["run_error"] = tail
                for _, _, b in p.spans:
                    broken.setdefault((b.doc, b.line), []).append(f"runtime: {tail}")
                    break
            else:
                for ln in r.stderr.splitlines():
                    if ln.strip():
                        stray_stderr.append(f"{p.name}: {ln.strip()}")
        summary["programs"].append(entry)

    summary["blocks_broken"] = len(broken)
    summary["broken"] = {f"{d}:{l}": msgs for (d, l), msgs in sorted(broken.items())}
    summary["warnings"] = warnings
    summary["stray_stderr"] = stray_stderr
    summary["steps"] = steps
    summary["minutes"] = round((time.monotonic() - t_start) / 60, 2)
    summary["log"] = str(log_path)
    log.close()

    print(f"Onramp clean-room: {len(programs)} binaries, "
          f"{summary['blocks_total']} rust blocks, {summary['blocks_broken']} broken, "
          f"{len(warnings)} deprecated-API warnings, "
          f"{len(stray_stderr)} stray stderr lines, {steps} steps, {summary['minutes']} min")
    for p in summary["programs"]:
        state = ("compile FAIL" if not p["compiled"]
                 else f"run exit {p['run_exit']}")
        print(f"  {p['bin']}: {state}")
        for e in p["compile_errors"]:
            print(f"    {e}")
        if p.get("run_error"):
            print(f"    runtime: {p['run_error']}")
    for w in warnings:
        print(f"  warning (not a failure): {w}")
    for e in stray_stderr:
        print(f"  stray stderr on a successful run: {e}")
    print(f"log: {log_path}")
    if args.json:
        args.json.write_text(json.dumps(summary, indent=2) + "\n")
    ok = summary["blocks_broken"] == 0 and not stray_stderr and all(
        p["compiled"] and p["run_exit"] == 0 for p in summary["programs"])
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
