#!/usr/bin/env python3
"""Switches a pull request newly names in the documents without any code reading them.

`xtask`'s `switches::documented_switches_are_read` lists every `VICTORY_*` name
the Markdown files give that no Rust source reads. `main` already has such
names, so the test fails as a whole; this compares its list on the head of a
pull request with its list on the base and fails only on names that are new.

usage: unread-switches.py <test output on base> <test output on head>
"""

import re
import sys
from pathlib import Path


def unread(path: str) -> dict[str, str]:
    text = Path(path).read_text(errors="replace")
    m = re.search(r"no Rust source reads: (.*)", text)
    if not m:
        return {}
    out = {}
    for item in m.group(1).split("; "):
        name = item.split(" ", 1)[0]
        where = re.search(r"\(named in (.*)\)", item)
        out[name] = where.group(1) if where else "?"
    return out


def ran(path: str) -> bool:
    return re.search(r"^running 1 test", Path(path).read_text(errors="replace"), re.M) is not None


def main() -> int:
    if not ran(sys.argv[2]):
        print("::error title=Switches::the test did not run on this pull request (does xtask build?)")
        return 1
    if not ran(sys.argv[1]):
        print("::notice title=Switches::the test did not run on the base branch; nothing to compare")
        return 0
    base, head = unread(sys.argv[1]), unread(sys.argv[2])
    new = sorted(set(head) - set(base))
    gone = sorted(set(base) - set(head))
    for name in new:
        print(f"::error title=Switch not read by the code::{name} is named in {head[name]} "
              "but no Rust source reads it (\"" + name + "\")")
    print(f"documented switches no code reads: {len(base)} on the base, {len(head)} here, "
          f"{len(new)} new, {len(gone)} fixed")
    return 1 if new else 0


if __name__ == "__main__":
    sys.exit(main())
