#!/usr/bin/env python3
"""Every commit of a pull request follows the rule in AGENTS.md, "Commits".

Conventional Commits: `type(scope)!: description`, the subject within 72
characters, the description in lower case and without a full stop, and a
`BREAKING CHANGE:` footer when `!` is given. Merge commits and cherry-picks
(`-x`, which keep their author's subject) are left out.

usage: commit-messages.py <base> <head>
"""

import re
import subprocess
import sys

TYPES = ("feat", "fix", "perf", "refactor", "test", "docs", "build", "ci", "chore", "revert")
SUBJECT = re.compile(
    r"^(?P<type>[a-z]+)(?:\((?P<scope>[a-z0-9_./,-]+)\))?(?P<bang>!)?: (?P<desc>\S.*)$"
)


def problems(subject: str, body: str) -> list[str]:
    found = []
    m = SUBJECT.match(subject)
    if not m:
        return ["subject is not `type(scope): description` (Conventional Commits)"]
    if m["type"] not in TYPES:
        found.append(f"type `{m['type']}` is not one of {', '.join(TYPES)}")
    if len(subject) > 72:
        found.append(f"subject is {len(subject)} characters, the limit is 72")
    if m["desc"][0].isupper():
        found.append("description starts with a capital letter")
    if subject.endswith("."):
        found.append("subject ends with a full stop")
    if m["bang"] and not re.search(r"^BREAKING[ -]CHANGE: \S", body, re.M):
        found.append("`!` is given but the body has no `BREAKING CHANGE:` footer")
    return found


def main() -> int:
    base, head = sys.argv[1], sys.argv[2]
    log = subprocess.run(
        ["git", "log", "--format=%H%x1f%P%x1f%s%x1f%b%x1e", f"{base}..{head}"],
        check=True, capture_output=True, text=True,
    ).stdout
    failed = 0
    checked = 0
    for entry in filter(None, (e.strip("\n") for e in log.split("\x1e"))):
        sha, parents, subject, body = entry.split("\x1f", 3)
        if len(parents.split()) > 1 or "(cherry picked from commit " in body:
            continue
        checked += 1
        for p in problems(subject, body):
            failed += 1
            print(f"::error title=Commit {sha[:9]}::{p}: {subject}")
    print(f"commit messages: {checked} checked, {failed} problem(s)")
    if failed:
        print("See AGENTS.md, \"Commits\". Fix with `git rebase -i` and `reword`, then force-push your branch.")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
