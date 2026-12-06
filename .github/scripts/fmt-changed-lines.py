#!/usr/bin/env python3
"""rustfmt, held to the lines a pull request changes.

Many files on `main` are not rustfmt-clean, so a whole-tree `cargo fmt --check`
would fail every pull request. This reads the output of
`cargo fmt --all --check -- --color never` and fails only on a hunk that
overlaps a line the pull request added or changed.

usage: fmt-changed-lines.py <base> <fmt-output-file>
"""

import re
import subprocess
import sys
from pathlib import Path

from changed_lines import changed_lines, touches


def fmt_hunks(text: str, root: Path) -> list[tuple[str, int, int, list[str]]]:
    """(path, first line, last line, diff lines) for every hunk rustfmt prints."""
    hunks = []
    cur = None
    for line in text.splitlines():
        m = re.match(r"Diff in (.+?):(\d+):$", line)
        if m:
            path = Path(m.group(1))
            try:
                path = path.resolve().relative_to(root)
            except ValueError:
                pass
            # [path, next line of the file, lines rustfmt would change, diff]
            cur = [path.as_posix(), int(m.group(2)), [], []]
            hunks.append(cur)
        elif cur is not None and line[:1] in (" ", "-", "+"):
            cur[3].append(line)
            if line[:1] == " ":
                cur[1] += 1
            elif line[:1] == "-":
                cur[2].append(cur[1])
                cur[1] += 1
            else:
                cur[2].append(cur[1])  # an insertion sits at the next line
    # Context lines are left out: only the lines rustfmt would remove or insert at count.
    return [(p, min(c), max(c), d) for p, _, c, d in hunks if c]


def main() -> int:
    base, fmt_out = sys.argv[1], sys.argv[2]
    root = Path(subprocess.run(["git", "rev-parse", "--show-toplevel"], check=True,
                               capture_output=True, text=True).stdout.strip()).resolve()
    changed = changed_lines(base)
    hunks = fmt_hunks(Path(fmt_out).read_text(errors="replace"), root)
    bad = [h for h in hunks if touches(changed, h[0], h[1], h[2])]
    left = len(hunks) - len(bad)
    for path, first, last, diff in bad:
        print(f"::error file={path},line={first},endLine={max(first, last)}::"
              "rustfmt would change lines this pull request touches")
        print(f"--- {path}:{first}")
        print("\n".join(diff))
    print(f"rustfmt: {len(bad)} hunk(s) on changed lines; "
          f"{left} hunk(s) elsewhere left as they are on the base branch")
    if bad:
        print("Format the lines you changed (cargo fmt, then keep only your hunks) and push again.")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
