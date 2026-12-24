#!/usr/bin/env python3
"""Onramp clean-room harness: run the Python SDK's first-use snippets.

A developer who has read nothing installs the wheel, then pastes the Python
blocks of `python/README.md` into one session, in page order. This script does
the same thing with malicious literalism and logs every command, deviation,
and failure:

* The README's blocks run in one namespace, verbatim. After a block fails, the
  next one still runs, so one failure does not hide another.
* A `print(...)  # text` line promises output: `text` must be printed.
* Each script in `python/examples/` runs as its docstring says.

Everything runs from an empty directory, so Python imports the installed wheel
and not the source tree.

Exit status is 0 only when every block and example runs, prints what it
promises, and writes nothing to stderr.

Usage:
    python3 scripts/onramp/clean_room_python.py [--work DIR]
    python3 scripts/onramp/clean_room_python.py --installed

The first form builds the wheel (it needs a Rust toolchain) and installs it in
a fresh virtual environment. `--installed` uses the `aletheiadb` package of the
interpreter that runs this script.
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
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
README = REPO / "python" / "README.md"
EXAMPLES = REPO / "python" / "examples"

BLOCK = re.compile(r"^```python\n(.*?)^```", re.MULTILINE | re.DOTALL)
PROMISE = re.compile(r"^\s*print\(.*\)\s+# (.+)$", re.MULTILINE)

# Runs in the interpreter under test. Reads [[line, code], ...] on stdin and
# writes one JSON result per block to the file named in argv[1].
SESSION = r"""
import contextlib, io, json, sys, traceback
namespace = {"__name__": "__main__"}
with open(sys.argv[1], "w", encoding="utf-8") as results:
    for line, code in json.load(sys.stdin):
        out, error, at = io.StringIO(), None, None
        try:
            with contextlib.redirect_stdout(out):
                exec(compile(code, "README", "exec"), namespace)
        except Exception as e:
            error = "%s: %s" % (type(e).__name__, e)
            frames = [f for f in traceback.extract_tb(e.__traceback__) if f.filename == "README"]
            at = line + (frames[-1].lineno if frames else getattr(e, "lineno", None) or 0)
        results.write(json.dumps({"line": line, "out": out.getvalue(), "error": error, "at": at}) + "\n")
        results.flush()
"""


def run(cmd: list[str], cwd: Path, **kwargs) -> subprocess.CompletedProcess:
    shown = " ".join("<session script>" if arg == SESSION else arg for arg in cmd)
    print(f"$ (cd {cwd}) {shown}", flush=True)
    started = time.monotonic()
    proc = subprocess.run(cmd, cwd=cwd, **kwargs)
    print(f"[exit {proc.returncode} in {time.monotonic() - started:.1f}s]", flush=True)
    return proc


def build_and_install(work: Path) -> str:
    """Build the wheel, install it in a fresh venv, and return its python."""
    venv = work / "venv"
    if venv.exists():
        shutil.rmtree(venv)
    dist = work / "dist"
    bindir = venv / ("Scripts" if os.name == "nt" else "bin")
    python = str(bindir / "python")
    env = {**os.environ}
    env.setdefault("CARGO_TARGET_DIR", str(work / "target"))
    print("DEVIATION: the wheel is built from this checkout, not downloaded from "
          "PyPI, so the README is checked against the code it ships with.")
    for cmd in (
        [sys.executable, "-m", "venv", str(venv)],
        [python, "-m", "pip", "install", "--quiet", "maturin>=1.5,<2.0"],
        [str(bindir / "maturin"), "build", "--quiet", "--manifest-path",
         str(REPO / "python" / "Cargo.toml"), "--out", str(dist)],
        [python, "-m", "pip", "install", "--quiet", "--no-index", "--find-links",
         str(dist), "aletheiadatabase"],
    ):
        run(cmd, work, env=env, check=True)
    return python


def check_readme(python: str, cwd: Path) -> tuple[int, list[str]]:
    """Run the README's blocks. Return the block count and the failures."""
    text = README.read_text(encoding="utf-8")
    blocks = [(text.count("\n", 0, m.start()) + 1, m.group(1)) for m in BLOCK.finditer(text)]
    results_file = cwd / "results.jsonl"
    proc = run([python, "-c", SESSION, str(results_file)], cwd, input=json.dumps(blocks),
               stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    results = {}
    if results_file.exists():
        for raw in results_file.read_text(encoding="utf-8").splitlines():
            result = json.loads(raw)
            results[result["line"]] = result

    failures = []
    for line, code in blocks:
        where = f"python/README.md:{line}"
        result = results.get(line)
        if result is None:
            failures.append(f"{where}: the interpreter stopped before the block ended")
            continue
        if result["error"]:
            failures.append(f"{where}: line {result['at']}: {result['error']}")
            continue
        printed = result["out"].splitlines()
        missing = [p for p in PROMISE.findall(code) if p.strip() not in printed]
        if missing:
            failures.append(f"{where}: did not print {missing}, printed {printed}")
    if proc.stderr.strip():
        failures.append(f"python/README.md: stderr: {proc.stderr.strip()}")
    return len(blocks), failures


def check_examples(python: str, cwd: Path) -> tuple[int, list[str]]:
    """Run each example script. Return the script count and the failures."""
    scripts = sorted(EXAMPLES.glob("*.py"))
    failures = []
    for script in scripts:
        proc = run([python, str(script)], cwd, stdout=subprocess.PIPE,
                   stderr=subprocess.PIPE, text=True)
        if proc.returncode != 0 or proc.stderr.strip():
            failures.append(f"python/examples/{script.name}: exit {proc.returncode}: "
                            f"{proc.stderr.strip()}")
    return len(scripts), failures


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--work", type=Path, help="work dir (default: fresh temp dir)")
    ap.add_argument("--installed", action="store_true",
                    help="use this interpreter's aletheiadb; do not build a wheel")
    args = ap.parse_args()

    started = time.monotonic()
    work = (args.work or Path(tempfile.mkdtemp(prefix="onramp-python-"))).resolve()
    work.mkdir(parents=True, exist_ok=True)
    python = sys.executable if args.installed else build_and_install(work)

    rundir = Path(tempfile.mkdtemp(prefix="run-", dir=work))
    blocks, broken_blocks = check_readme(python, rundir)
    scripts, broken_scripts = check_examples(python, rundir)

    print(f"Onramp Python clean-room: {blocks} README blocks, {len(broken_blocks)} broken; "
          f"{scripts} examples, {len(broken_scripts)} broken; "
          f"{(time.monotonic() - started) / 60:.1f} min")
    for failure in broken_blocks + broken_scripts:
        print(f"  BROKEN {failure}")
    if blocks == 0 or scripts == 0:
        print("  BROKEN found no README blocks or no examples to run")
        return 1
    return 1 if broken_blocks or broken_scripts else 0


if __name__ == "__main__":
    sys.exit(main())
