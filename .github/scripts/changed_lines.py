"""The lines a pull request adds or changes, shared by the scoped checks."""

import re
import subprocess


def changed_lines(base: str, pattern: str = "*.rs") -> dict[str, list[tuple[int, int]]]:
    """Per file, the line ranges (inclusive, in the new file) the diff from `base` touches."""
    out = subprocess.run(
        ["git", "diff", "-U0", "--diff-filter=AMR", base, "HEAD", "--", pattern],
        check=True, capture_output=True, text=True,
    ).stdout
    ranges: dict[str, list[tuple[int, int]]] = {}
    path = None
    for line in out.splitlines():
        if line.startswith("+++ "):
            path = line[6:] if line.startswith("+++ b/") else None
        elif line.startswith("@@") and path:
            m = re.match(r"@@ -\S+ \+(\d+)(?:,(\d+))? @@", line)
            start, count = int(m.group(1)), int(m.group(2) or 1)
            # A pure deletion (count 0) still marks the line it happened at.
            ranges.setdefault(path, []).append((start, start + max(count, 1) - 1))
    return ranges


def touches(ranges: dict[str, list[tuple[int, int]]], path: str, first: int, last: int) -> bool:
    return any(a <= last and first <= b for a, b in ranges.get(path, []))
