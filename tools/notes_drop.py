#!/usr/bin/env python3
"""Remove closed findings entries from the notes/ findings documents.

Usage: python3 tools/notes_drop.py ID [ID ...]

Each ID (e.g. BUG-009, VAL-003) names a `## ID - title` section in one of
notes/bugs.md or notes/hygiene-*.md. The section runs to the next `## `
heading or the end of the file and is removed whole. Exits non-zero if any
ID is not found, after removing the ones that were.
"""

import pathlib
import re
import sys

NOTES = pathlib.Path(__file__).resolve().parent.parent / "notes"


def documents():
    return [NOTES / "bugs.md", *sorted(NOTES.glob("hygiene-*.md"))]


def drop(text, ident):
    pattern = re.compile(
        rf"^## {re.escape(ident)} - .*?(?=^## |\Z)", re.MULTILINE | re.DOTALL
    )
    new, n = pattern.subn("", text, count=1)
    return new, n == 1


def main(ids):
    missing = []
    for ident in ids:
        for path in documents():
            if not path.exists():
                continue
            text = path.read_text()
            new, found = drop(text, ident)
            if found:
                path.write_text(new.rstrip("\n") + "\n")
                print(f"{ident}: removed from {path.name}")
                break
        else:
            missing.append(ident)
    for ident in missing:
        print(f"{ident}: not found", file=sys.stderr)
    return 1 if missing else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
