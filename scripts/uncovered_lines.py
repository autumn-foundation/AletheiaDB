#!/usr/bin/env python3
"""List the source lines an lcov report never ran, as ranges per file.

Usage: scripts/uncovered_lines.py lcov.info [ROOT] [TOP]

Prints one line per file, most-missed first: the count of zero-hit lines,
the path (relative to ROOT when given), and the zero-hit lines as ranges
(`12-15,40`). TOP limits the output to that many files (default 60). Region
coverage has no per-line form in lcov; zero-hit lines are the closest
stand-in, so this is where to look for missed regions (Issue #3948).
"""

import sys


def zero_hit_lines(path, root=""):
    """Yield (file, sorted zero-hit line numbers) for each source file."""
    source, hits = None, {}
    with open(path, encoding="utf-8") as report:
        for raw in report:
            line = raw.rstrip("\n")
            if line.startswith("SF:"):
                source, hits = line[3:], {}
            elif line.startswith("DA:"):
                number, count = line[3:].split(",")[:2]
                number = int(number)
                hits[number] = hits.get(number, 0) + int(count)
            elif line == "end_of_record" and source is not None:
                missed = sorted(n for n, count in hits.items() if count == 0)
                if missed:
                    yield source.removeprefix(root), missed
                source = None


def ranges(numbers):
    """Collapse sorted line numbers into `a-b,c` form."""
    parts, start, prev = [], None, None
    for number in numbers:
        if start is None:
            start = prev = number
        elif number == prev + 1:
            prev = number
        else:
            parts.append(f"{start}-{prev}" if prev != start else str(start))
            start = prev = number
    if start is not None:
        parts.append(f"{start}-{prev}" if prev != start else str(start))
    return ",".join(parts)


def main(argv):
    if len(argv) < 2:
        print(__doc__.strip(), file=sys.stderr)
        return 2
    root = argv[2].rstrip("/") + "/" if len(argv) > 2 and argv[2] else ""
    top = int(argv[3]) if len(argv) > 3 else 60
    files = sorted(zero_hit_lines(argv[1], root), key=lambda f: -len(f[1]))
    for source, missed in files[:top]:
        print(f"{len(missed):5d}  {source}  {ranges(missed)}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
