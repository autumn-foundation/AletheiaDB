#!/usr/bin/env python3
"""Move inline `#[cfg(test)] mod name { ... }` blocks into sibling files.

Phase 3 of the workspace reorganization (ADR-0071 D2,
docs/plans/2026-12-01-workspace-reorganization.md). For `src/a/b.rs` with

    #[cfg(test)]
    mod tests {
        use super::*;
        ...
    }

the body moves to `src/a/b/tests.rs` and `b.rs` keeps

    #[cfg(test)]
    mod tests;

Only top-level modules (the `mod` line at column 0) whose attributes include a
`cfg` that names `test` are moved. The body is cut out with a small Rust lexer,
so braces in strings and comments do not end the block, and lines that start
inside a string literal keep their indentation. Relative `include_str!` and
`include_bytes!` paths in the body get a `../` prefix, because the body now
lives one directory down.

A file is skipped, with the reason printed, if it is a crate root, if it is
already a test file, if the target file exists, or if the body has a
`#[path]` attribute.

Usage:
    python3 scripts/move_inline_tests.py [--dry-run] PATH...

PATH is a file or a directory (searched recursively for `.rs` files). Run
`cargo fmt --all` afterwards; the moved code is already formatted, but a
rewrapped `include_str!` line may change.
"""

from __future__ import annotations

import argparse
import re
import sys
from dataclasses import dataclass
from pathlib import Path

MOD_LINE = re.compile(r"^(?P<vis>pub(?:\([^)]*\))? )?mod (?P<name>[A-Za-z_][A-Za-z0-9_]*) \{\s*$")
TEST_CFG = re.compile(r"cfg\((?:[^\n]*[(, ])?test\b")
NOT_TEST = re.compile(r"not\(\s*test\s*\)")
INCLUDE = re.compile(r'(include_(?:str|bytes)!\(\s*)"(?P<path>[^"]+)"')
CRATE_ROOTS = {"lib.rs", "main.rs", "build.rs"}


class LexError(Exception):
    pass


def line_starts_in_string(src: str) -> tuple[list[bool], list[int]]:
    """Lex `src` and return, per line, whether the line starts inside a string
    literal or block comment, and the brace depth at the start of each line
    (counting only braces in code)."""
    in_literal: list[bool] = [False]
    depth_at: list[int] = [0]
    depth = 0
    i = 0
    n = len(src)
    state = "code"
    raw_hashes = 0
    comment_depth = 0

    def ident_char(c: str) -> bool:
        return c.isalnum() or c == "_"

    while i < n:
        c = src[i]
        if c == "\n":
            if state == "line_comment":
                state = "code"
            in_literal.append(state in ("string", "raw_string", "block_comment"))
            depth_at.append(depth)
            i += 1
            continue
        if state == "code":
            if c == "/" and src.startswith("//", i):
                state = "line_comment"
                i += 2
                continue
            if c == "/" and src.startswith("/*", i):
                state = "block_comment"
                comment_depth = 1
                i += 2
                continue
            prev = src[i - 1] if i > 0 else " "
            if c in "rb" and not ident_char(prev):
                # Raw strings: r"..", r#".."#, br"..", br#".."#.
                j = i + 1 if c == "r" else (i + 2 if src.startswith("br", i) else -1)
                if j > 0:
                    k = j
                    while k < n and src[k] == "#":
                        k += 1
                    if k < n and src[k] == '"':
                        state = "raw_string"
                        raw_hashes = k - j
                        i = k + 1
                        continue
            if c == '"':
                state = "string"
                i += 1
                continue
            if c == "'":
                # Char literal or lifetime/label.
                if src.startswith("\\", i + 1):
                    end = src.find("'", i + 2)
                    if end == -1:
                        raise LexError(f"unterminated char literal at offset {i}")
                    # Handle '\'' and '\\'.
                    if src[i + 2] in "'\\":
                        end = i + 3
                    i = end + 1
                    continue
                if i + 2 < n and src[i + 2] == "'":
                    i += 3
                    continue
                # Multi-byte char literal like 'é'.
                if i + 1 < n and ord(src[i + 1]) > 127:
                    end = src.find("'", i + 1)
                    if 0 < end - i <= 3:
                        i = end + 1
                        continue
                i += 1
                continue
            if c == "{":
                depth += 1
            elif c == "}":
                depth -= 1
            i += 1
            continue
        if state == "line_comment":
            i += 1
            continue
        if state == "block_comment":
            if src.startswith("/*", i):
                comment_depth += 1
                i += 2
                continue
            if src.startswith("*/", i):
                comment_depth -= 1
                i += 2
                if comment_depth == 0:
                    state = "code"
                continue
            i += 1
            continue
        if state == "string":
            if c == "\\":
                # An escaped newline (line continuation) still ends the line.
                i += 1 if src.startswith("\n", i + 1) else 2
                continue
            if c == '"':
                state = "code"
            i += 1
            continue
        if state == "raw_string":
            if c == '"' and src.startswith("#" * raw_hashes, i + 1):
                state = "code"
                i += 1 + raw_hashes
                continue
            i += 1
            continue
    if state not in ("code", "line_comment"):
        raise LexError(f"file ends inside {state}")
    if len(in_literal) != src.count("\n") + 1:
        raise LexError("lexer lost track of line breaks")
    return in_literal, depth_at


@dataclass
class Block:
    attr_start: int  # first attribute line
    mod_line: int  # `mod name {` line
    end_line: int  # closing `}` line
    name: str
    vis: str


def find_blocks(lines: list[str], depth_at: list[int]) -> list[Block]:
    blocks: list[Block] = []
    i = 0
    while i < len(lines):
        m = MOD_LINE.match(lines[i])
        if not m or depth_at[i] != 0:
            i += 1
            continue
        # Walk back over attributes and doc comments directly above.
        start = i
        while start > 0 and (
            lines[start - 1].startswith("#[") or lines[start - 1].startswith("///")
        ):
            start -= 1
        # Doc comments are walked over but never decide: a doc line that
        # quotes `#[cfg(test)]` does not gate the module.
        attrs = "\n".join(l for l in lines[start:i] if l.startswith("#["))
        if not TEST_CFG.search(attrs) or NOT_TEST.search(attrs):
            i += 1
            continue
        # The block ends on the first line after it that starts at depth 0
        # and is a lone `}`.
        end = i + 1
        while end < len(lines) and not (depth_at[end] == 1 and lines[end] == "}"):
            end += 1
        if end >= len(lines):
            raise LexError(f"no closing brace for `mod {m['name']}` at line {i + 1}")
        blocks.append(Block(start, i, end, m["name"], m["vis"] or ""))
        i = end + 1
    return blocks


def dedent_body(body: list[str], in_literal: list[bool]) -> list[str]:
    out = []
    for line, literal in zip(body, in_literal):
        if literal:
            out.append(line)
        elif line.startswith("    "):
            out.append(line[4:])
        elif line.strip() == "":
            out.append("")
        else:
            raise LexError(f"body line is not indented: {line!r}")
    while out and out[0] == "":
        out.pop(0)
    while out and out[-1] == "":
        out.pop()
    return out


def rewrite_includes(text: str) -> str:
    def fix(m: re.Match[str]) -> str:
        path = m["path"]
        if path.startswith("/"):
            return m.group(0)
        return f'{m.group(1)}"../{path}"'

    return INCLUDE.sub(fix, text)


def skip_reason(path: Path) -> str | None:
    if path.name in CRATE_ROOTS or "bin" in path.parts:
        return "crate root"
    if path.name == "tests.rs" or path.stem.endswith("_tests") or "tests" in path.parts[:-1]:
        return "already a test file"
    return None


def process(path: Path, dry_run: bool) -> list[str]:
    reason = skip_reason(path)
    if reason:
        return []
    src = path.read_text(encoding="utf-8")
    lines = src.split("\n")
    try:
        in_literal, depth_at = line_starts_in_string(src)
        blocks = find_blocks(lines, depth_at)
    except LexError as e:
        return [f"SKIP {path}: {e}"]
    if not blocks:
        return []
    module_dir = path.with_suffix("")
    report = []
    new_files: dict[Path, str] = {}
    for b in blocks:
        target = module_dir / f"{b.name}.rs"
        if target.exists() or target in new_files:
            return [f"SKIP {path}: {target} exists"]
        body_lines = lines[b.mod_line + 1 : b.end_line]
        body_literal = in_literal[b.mod_line + 1 : b.end_line]
        try:
            body = dedent_body(body_lines, body_literal)
        except LexError as e:
            return [f"SKIP {path}: {e}"]
        text = "\n".join(body) + "\n"
        if "#[path" in text:
            return [f"SKIP {path}: `mod {b.name}` has a #[path] attribute"]
        new_files[target] = rewrite_includes(text)
        report.append(f"MOVE {path} `mod {b.name}` ({len(body)} lines) -> {target}")
    # Rebuild the parent, last block first so earlier indices stay valid.
    for b in reversed(blocks):
        decl = lines[b.attr_start : b.mod_line] + [f"{b.vis}mod {b.name};"]
        lines[b.attr_start : b.end_line + 1] = decl
    if not dry_run:
        module_dir.mkdir(exist_ok=True)
        for target, text in new_files.items():
            target.write_text(text, encoding="utf-8")
        path.write_text("\n".join(lines), encoding="utf-8")
    return report


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("paths", nargs="+", type=Path)
    parser.add_argument("--dry-run", action="store_true", help="report, change nothing")
    args = parser.parse_args()
    files: list[Path] = []
    for p in args.paths:
        if p.is_dir():
            files.extend(sorted(p.rglob("*.rs")))
        elif p.suffix == ".rs":
            files.append(p)
        else:
            print(f"not a .rs file or directory: {p}", file=sys.stderr)
            return 2
    moved = 0
    for f in files:
        for line in process(f, args.dry_run):
            print(line)
            moved += line.startswith("MOVE")
    print(f"{moved} module(s) {'would move' if args.dry_run else 'moved'}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
