# SPDX-License-Identifier: BSD-3-Clause
# Copyright Contributors to the OpenEXR Project.
"""Moves the citations of upstream code (`file.c:10-20 @ v3.5.3`) to a later release (PLAN.md §12).

  uv run --no-project python -I scripts/move_citations.py <old tag> <new tag> [--ojph OLD NEW] [--write] <file>...

Each cited range is found again in the new tag through `git diff`. A range none of whose lines
changed gets its new line numbers, and the version after its `@` becomes the new one. A range
that touches a changed line keeps its old numbers and version, and is listed: its port has to be
looked at, and its citation moved by hand. So what still says the old version after a run is what
is left to port. A range that is the whole file (a module's header) only gets the new length.
Without --write nothing is changed.
"""

import argparse
import os
import re
import subprocess

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
UP = os.path.join(ROOT, "upstream", "openexr")
GAP = r"(?:\s*\n\s*(?://[/!]?|\#|\*)?\s*|\s+)"
RANGE = r"\d+(?:-\d+)?"
CITE = re.compile(
    r"(?P<path>[\w./{},-]*\w\.(?:cpp|c|h|txt|py|cmake|rst))`?:(?P<ranges>" + RANGE
    + r"(?:`?(?:,|" + GAP + r"and)" + GAP + r"`?" + RANGE + r"(?![\w.]))*)")


def git(*args):
    return subprocess.run(["git", "-C", UP, *args], check=True, capture_output=True,
                          text=True, encoding="utf-8").stdout


class Moves:
    """Old line -> new line of one file, None where the line changed."""

    def __init__(self, old, new, path):
        self.hunks = []
        for m in re.finditer(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@",
                             git("diff", "-U0", old, new, "--", path), flags=re.M):
            a, an, b, bn = (int(x) if x is not None else 1 for x in m.groups())
            self.hunks.append((a, an, bn))
        self.whole = tuple(git("show", f"{tag}:{path}").count("\n") for tag in (old, new))

    def range(self, first, last):
        if first == 1 and last >= self.whole[0]:
            return 1, self.whole[1]
        shift = 0
        for a, an, bn in self.hunks:
            if an == 0:  # lines added after line a
                if a < first:
                    shift += bn
                elif a < last:
                    return None
            elif a + an - 1 < first:
                shift += bn - an
            elif a <= last:
                return None
        return first + shift, last + shift


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("old")
    ap.add_argument("new")
    ap.add_argument("--ojph", nargs=2, default=None, metavar=("OLD", "NEW"))
    ap.add_argument("--write", action="store_true")
    ap.add_argument("files", nargs="+")
    args = ap.parse_args()

    paths = git("ls-tree", "-r", "--name-only", args.old).splitlines()
    changed = set(git("diff", "--diff-filter=M", "--name-only", args.old, args.new).splitlines())
    by_name = {}
    for p in paths:
        by_name.setdefault(os.path.basename(p), []).append(p)
    moves = {p: Moves(args.old, args.new, p) for p in changed}
    bump = {args.old: args.new}
    names = re.escape(args.old)
    if args.ojph:
        bump[args.ojph[0]] = args.ojph[1]
        names += "|OpenJPH" + GAP + "(?P<ojph>" + re.escape(args.ojph[0]) + ")"
    tag_re = re.compile("@" + GAP + "(?P<tag>" + names + r")(?!\w)")
    todo = 0
    for file in args.files:
        with open(file, encoding="utf-8", newline="") as fh:
            text = fh.read()
        edits, stuck = [], []
        for m in CITE.finditer(text):
            path = m["path"]
            found = [path] if path in paths else by_name.get(os.path.basename(path), [])
            found = [p for p in found if p.endswith(path)] or found
            core = [p for p in found if p.startswith("src/lib/OpenEXRCore/")] or found
            hit = [p for p in core if p in changed]
            if not hit:
                continue
            for r in re.finditer(RANGE, m["ranges"]):
                at = m.start("ranges") + r.start()
                first, _, last = r[0].partition("-")
                to = moves[hit[0]].range(int(first), int(last or first))
                if to is None:
                    line = text.count("\n", 0, at) + 1
                    print(f"{file}:{line}: {hit[0]}:{r[0]} changed")
                    stuck.append(m.start())
                    todo += 1
                    break
                new = f"{to[0]}-{to[1]}" if last else f"{to[0]}"
                edits.append((m.start(), at, at + len(r[0]), new))
        # a version belongs to the citations since the version before it
        before = 0
        for t in tag_re.finditer(text):
            if any(before <= s < t.start() for s in stuck):
                edits = [e for e in edits if not before <= e[0] < t.start()]
            else:
                at = "ojph" if args.ojph and t["ojph"] else "tag"
                edits.append((t.start(), t.start(at), t.end(at), bump[t[at]]))
            before = t.end()
        for _, a, b, new in sorted(edits, key=lambda e: -e[1]):
            text = text[:a] + new + text[b:]
        if args.write and edits:
            with open(file, "w", encoding="utf-8", newline="") as fh:
                fh.write(text)
    print(f"{todo} citations of changed code")


if __name__ == "__main__":
    main()
