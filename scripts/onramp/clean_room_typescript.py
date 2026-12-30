#!/usr/bin/env python3
"""Onramp clean-room harness: run the TypeScript SDK's first-use snippets.

A developer who has read nothing starts the server the way
`clients/typescript/README.md` says, installs the package in an empty project,
and pastes the page's TypeScript blocks. This script does the same thing with
malicious literalism, against a real server, and logs every command, deviation,
and failure:

* The Quickstart's `bash` block that starts `aletheia-server` runs verbatim from
  this checkout. When the page has no such block, that is a failure, and the
  harness starts the server with its default settings so that the rest of the
  page is still checked.
* The first `ts` block is saved as `quickstart.mts` and runs verbatim, with the
  page's `bash` block that names that file when there is one. Each later block
  continues its story: it runs after the first block, in a block scope of its
  own, with its imports at the top of the file.
* A `console.log(...); // "text"` line promises output: `text` must be printed.
* Each script in `clients/typescript/examples/` runs alone, on a new server,
  with only the API key set.

README programs are type-checked in strict mode before they run. (The SDK's own
`npm run typecheck` covers the examples.)

Exit status is 0 only when every block and example type-checks, exits 0, prints
what it promises, and writes nothing to stderr.

Usage:
    python3 scripts/onramp/clean_room_typescript.py [--work DIR]
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
SDK = REPO / "clients" / "typescript"
README = SDK / "README.md"
DOC = "clients/typescript/README.md"

FENCED = re.compile(r"^```(ts|bash)\n(.*?)^```", re.MULTILINE | re.DOTALL)
IMPORT = re.compile(r"^import .*?;[ \t]*$", re.MULTILINE | re.DOTALL)
PROMISE = re.compile(r'^\s*console\.log\(.*\);\s*// "(.+)"$', re.MULTILINE)
KEY_IN_DOC = re.compile(r"ALETHEIA_API_KEY=(\S+)")

SERVER_URL = "http://localhost:1963"
DEFAULT_SERVER = "cargo run -p aletheia-server"
# Used only when the README does not set a key.
FALLBACK_KEY = "onramp-clean-room-key"
TSC_FLAGS = ["--noEmit", "--strict", "--target", "es2022", "--module", "nodenext",
             "--moduleResolution", "nodenext", "--skipLibCheck", "--types", "node"]


def run(cmd: list[str], cwd: Path, **kwargs) -> subprocess.CompletedProcess:
    print(f"$ (cd {cwd}) {' '.join(cmd)}", flush=True)
    started = time.monotonic()
    proc = subprocess.run([shutil.which(cmd[0]) or cmd[0], *cmd[1:]], cwd=cwd, **kwargs)
    print(f"[exit {proc.returncode} in {time.monotonic() - started:.1f}s]", flush=True)
    return proc


def readme_blocks() -> list[tuple[int, str, str]]:
    """Each fenced block of the README as (first code line, language, code)."""
    text = README.read_text(encoding="utf-8")
    return [(text.count("\n", 0, m.start()) + 2, m.group(1), m.group(2))
            for m in FENCED.finditer(text)]


def listening() -> bool:
    try:
        urllib.request.urlopen(f"{SERVER_URL}/status", timeout=2)
    except urllib.error.HTTPError:
        return True  # 401: up, and wants a key
    except OSError:
        return False
    return True


def start_server(script: str, key: str | None, work: Path) -> subprocess.Popen:
    """Run the documented server commands and wait for the port to answer."""
    env = {k: v for k, v in os.environ.items() if not k.startswith(("ALETHEIA", "AUTUMN_"))}
    if key is not None:
        env["ALETHEIADB_BOOTSTRAP_ADMIN_KEY"] = key
    print(f"$ (cd {REPO}) {script.strip()} &", flush=True)
    with (work / "server.log").open("w", encoding="utf-8") as log:
        server = subprocess.Popen(["bash", "-ec", script], cwd=REPO, env=env, stdout=log,
                                  stderr=subprocess.STDOUT, start_new_session=True)
    deadline = time.monotonic() + 60
    while not listening():
        if server.poll() is not None or time.monotonic() > deadline:
            stop_server(server)
            sys.exit(f"BROKEN the server did not listen on {SERVER_URL}:\n"
                     + (work / "server.log").read_text(encoding="utf-8")[-4000:])
        time.sleep(0.2)
    return server


def stop_server(server: subprocess.Popen) -> None:
    """Stop the whole process group and wait until the port is free."""
    for sig in (signal.SIGTERM, signal.SIGKILL):
        try:
            os.killpg(server.pid, sig)
        except ProcessLookupError:
            return
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            server.poll()
            if not listening():
                server.wait(timeout=20)
                return
            time.sleep(0.1)


def make_project(work: Path) -> Path:
    """An empty npm project with the SDK installed from its own tarball."""
    print("DEVIATION: the package is packed from this checkout, not downloaded from "
          "npm, so the README is checked against the code it ships with.")
    for cmd in (["npm", "ci", "--no-audit", "--no-fund"], ["npm", "run", "build"],
                ["npm", "pack", "--pack-destination", str(work)]):
        run(cmd, SDK, check=True, stdout=subprocess.DEVNULL)
    project = work / "project"
    shutil.rmtree(project, ignore_errors=True)
    project.mkdir()
    tarball = next(work.glob("aletheiadatabase-client-*.tgz"))
    run(["npm", "init", "-y"], project, check=True, stdout=subprocess.DEVNULL)
    run(["npm", "install", "--no-audit", "--no-fund", str(tarball), "typescript@5",
         "@types/node@20", "tsx@4"], project, check=True, stdout=subprocess.DEVNULL)
    return project


def story(first: str, block: str) -> str:
    """The first block, then `block` in its own scope, with all imports on top."""
    if block is first:
        return first
    imports = "\n".join(dict.fromkeys(IMPORT.findall(block)))
    return f"{imports}\n{first}\n{{\n{IMPORT.sub('', block)}\n}}\n"


def type_check(source: Path) -> str | None:
    tsc = run(["npx", "--no-install", "tsc", *TSC_FLAGS, source.name], source.parent,
              stdout=subprocess.PIPE, text=True)
    return f"type check: {tsc.stdout.strip()}" if tsc.returncode else None


def execute(cmd: list[str], cwd: Path, env: dict[str, str], promises: list[str]) -> str | None:
    """Run one program. Return what went wrong, or None."""
    proc = run(cmd, cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
               text=True, timeout=60)
    if proc.returncode != 0:
        errors = [ln for ln in proc.stderr.splitlines() if "Error" in ln]
        return f"exit {proc.returncode}: {(errors or [proc.stderr])[0].strip()}"
    if proc.stderr.strip():
        return f"stderr: {proc.stderr.strip()}"
    printed = proc.stdout.splitlines()
    missing = [p for p in promises if p not in printed]
    return f"did not print {missing}, printed {printed}" if missing else None


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--work", type=Path, help="work dir (default: fresh temp dir)")
    args = ap.parse_args()

    started = time.monotonic()
    work = (args.work or Path(tempfile.mkdtemp(prefix="onramp-typescript-"))).resolve()
    work.mkdir(parents=True, exist_ok=True)
    if listening():
        sys.exit(f"BROKEN something already listens on {SERVER_URL}; stop it first")

    blocks = readme_blocks()
    snippets = [(line, code) for line, lang, code in blocks if lang == "ts"]
    shell = [code for _, lang, code in blocks if lang == "bash"]
    examples = sorted((SDK / "examples").glob("*.ts"))
    if not snippets or not examples:
        sys.exit("BROKEN found no README blocks or no examples to run")

    failures = []
    documented = next((code for code in shell if "aletheia-server" in code), None)
    server_script = documented or DEFAULT_SERVER
    keys = KEY_IN_DOC.findall("\n".join(shell))
    key = keys[0] if keys else FALLBACK_KEY
    if documented is None:
        failures.append(f"{DOC}: does not say how to start a server")
        print("DEVIATION: the harness starts the server with its default settings.")
    # Build first, so that the wait for the server does not include the compiler.
    run(["bash", "-ec", server_script.replace("cargo run", "cargo build")], REPO, check=True)
    project = make_project(work)

    def server() -> subprocess.Popen:
        return start_server(server_script, None if documented else key, work)

    base_env = {k: v for k, v in os.environ.items() if not k.startswith("ALETHEIA")}
    env = {**base_env, "ALETHEIA_API_KEY": key}
    tsx = str(project / "node_modules" / ".bin" / "tsx")
    run_quickstart = next((code for code in shell if "quickstart.mts" in code), None)

    broken = 0
    first = snippets[0][1]
    process = server()
    try:
        for line, code in snippets:
            program = story(first, code)
            source = project / ("quickstart.mts" if code is first else f"readme_{line}.mts")
            source.write_text(program, encoding="utf-8")
            if code is first and run_quickstart:
                cmd, cmd_env = ["bash", "-ec", run_quickstart], base_env
            else:
                cmd, cmd_env = [tsx, source.name], env
            problem = type_check(source) or execute(cmd, project, cmd_env,
                                                    PROMISE.findall(program))
            if problem:
                broken += 1
                failures.append(f"{DOC}:{line}: {problem}")
    finally:
        stop_server(process)

    broken_examples = 0
    for example in examples:
        process = server()
        try:
            problem = execute([tsx, f"examples/{example.name}"], SDK, env, [])
        finally:
            stop_server(process)
        if problem:
            broken_examples += 1
            failures.append(f"clients/typescript/examples/{example.name}: {problem}")

    print(f"Onramp TypeScript clean-room: {len(snippets)} README blocks, {broken} broken; "
          f"{len(examples)} examples, {broken_examples} broken; "
          f"{(time.monotonic() - started) / 60:.1f} min")
    for failure in failures:
        print(f"  BROKEN {failure}")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
