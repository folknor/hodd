#!/usr/bin/env python3
"""Remove closed findings entries from the notes/ findings documents.

Usage: python3 tools/notes_drop.py ID [ID ...]

Each ID (e.g. BUG-009, VAL-003) names a `## ID - title` section in one of
the notes/*.md documents. The section runs to the next `## `
heading outside a fenced code block or the end of the file and is removed whole.
Exits non-zero if any ID is not found, after removing the ones that were.
"""

import pathlib
import re
import sys

NOTES = pathlib.Path(__file__).resolve().parent.parent / "notes"
FENCE = re.compile(r"^ {0,3}(`{3,}|~{3,})(.*)$")


def documents():
    return sorted(NOTES.glob("*.md"))


def drop(text, ident):
    heading = f"## {ident} - "
    start = None
    fence = None
    offset = 0
    for line in text.splitlines(keepends=True):
        marker = FENCE.match(line.rstrip("\r\n"))
        if marker:
            run, info = marker.groups()
            if fence is None:
                if run[0] == "~" or "`" not in info:
                    fence = run
            elif run[0] == fence[0] and len(run) >= len(fence) and not info.strip(" \t"):
                fence = None
        elif fence is None and line.startswith("## "):
            if start is not None:
                return text[:start] + text[offset:], True
            if line.startswith(heading):
                start = offset
        offset += len(line)
    if start is not None:
        return text[:start], True
    return text, False


def main(ids):
    missing = []
    for ident in ids:
        for path in documents():
            if not path.exists():
                continue
            text = path.read_text(encoding="utf-8")
            new, found = drop(text, ident)
            if found:
                path.write_text(new.rstrip("\n") + "\n", encoding="utf-8")
                print(f"{ident}: removed from {path.name}")
                break
        else:
            missing.append(ident)
    for ident in missing:
        print(f"{ident}: not found", file=sys.stderr)
    return 1 if missing else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
