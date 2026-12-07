#!/usr/bin/env python3
"""List the functions an lcov report never ran, grouped by file.

Usage: scripts/uncovered_functions.py lcov.info [ROOT]

Prints `file:line<TAB>name` (paths relative to ROOT when given) for every function with zero hits, then a count
per file, most-missed first. Names are mangled; pipe through `rustfilt` to
read them. A generic function counts as run if any instantiation ran.
The coverage job runs this so a CI log names the uncovered functions
(Issue #3948).
"""

import collections
import sys


def uncovered(path, root=""):
    """Yield (file, line, name) for each function with no hits."""
    source, lines, hits = None, {}, collections.Counter()
    with open(path, encoding="utf-8") as report:
        for raw in report:
            line = raw.rstrip("\n")
            if line.startswith("SF:"):
                source, lines, hits = line[3:], {}, collections.Counter()
            elif line.startswith("FN:"):
                number, name = line[3:].split(",", 1)
                lines.setdefault(name, int(number))
            elif line.startswith("FNDA:"):
                count, name = line[5:].split(",", 1)
                hits[name] += int(count)
            elif line == "end_of_record" and source is not None:
                rel = source.removeprefix(root)
                # One entry per source location: a generic function's
                # instantiations share it.
                by_location = collections.defaultdict(list)
                for name, number in lines.items():
                    by_location[number].append(name)
                for number, names in sorted(by_location.items()):
                    if all(hits[n] == 0 for n in names):
                        yield rel, number, names[0]
                source = None


def main(argv):
    if len(argv) < 2:
        print(__doc__.strip(), file=sys.stderr)
        return 2
    root = argv[2].rstrip("/") + "/" if len(argv) > 2 else ""
    per_file = collections.Counter()
    for source, number, name in uncovered(argv[1], root):
        per_file[source] += 1
        print(f"{source}:{number}\t{name}")
    print(f"\n{sum(per_file.values())} uncovered functions")
    for source, count in per_file.most_common():
        print(f"{count:5d}  {source}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
