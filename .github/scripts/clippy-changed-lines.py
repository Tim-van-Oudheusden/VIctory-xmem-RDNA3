#!/usr/bin/env python3
"""Clippy and compiler warnings, held to the lines a pull request changes.

`main` does not pass `cargo clippy -- -D warnings` as a whole (older code in
the shader translator and the loader), so this reads
`cargo clippy --message-format=json` and fails on

- a warning or error whose primary span overlaps a line the pull request added
  or changed,
- an error that is not a Clippy lint, wherever it points (the code does not
  compile, or breaks a lint the workspace denies).

usage: clippy-changed-lines.py <base> <clippy json output>
"""

import json
import re
import sys
from pathlib import Path

from changed_lines import changed_lines, touches


def main() -> int:
    base, path = sys.argv[1], sys.argv[2]
    changed = changed_lines(base)
    seen = set()
    bad, elsewhere, broken = [], 0, []
    for raw in Path(path).read_text(errors="replace").splitlines():
        if not raw.startswith("{"):
            continue
        msg = json.loads(raw)
        if msg.get("reason") != "compiler-message":
            continue
        m = msg["message"]
        if m["level"] not in ("warning", "error"):
            continue
        key = m.get("rendered")
        if key in seen:  # the same diagnostic from the lib and its test build
            continue
        seen.add(key)
        code = (m.get("code") or {}).get("code") or ""
        if re.match(r"aborting due to|\d+ warnings? (emitted|generated)|warning: \d+ warnings", m["message"]):
            continue
        if m["level"] == "error" and not code.startswith("clippy::"):
            # A compile error, or a lint the workspace denies: main compiles,
            # so this is new wherever it points.
            broken.append(m.get("rendered") or m["message"])
            continue
        hit = None
        for s in (s for s in m["spans"] if s["is_primary"]):
            file = s["file_name"].replace("\\", "/")
            if touches(changed, file, s["line_start"], s["line_end"]):
                hit = (file, s["line_start"], s["line_end"])
                break
        if hit is None:
            elsewhere += 1
            continue
        bad.append((hit, m))
    for (file, first, last), m in bad:
        text = m["message"].replace("\n", " ")
        print(f"::error file={file},line={first},endLine={last}::{text}")
        print(m.get("rendered") or "")
    for b in broken:
        print("::error title=Does not compile::" + b.splitlines()[0])
        print(b)
    print(f"clippy: {len(bad)} diagnostic(s) on changed lines; "
          f"{elsewhere} elsewhere left as they are on the base branch")
    return 1 if bad or broken else 0


if __name__ == "__main__":
    sys.exit(main())
