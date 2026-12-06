#!/usr/bin/env python3
"""Hold a `cargo test --no-fail-fast` log against the list of known failures.

The suites have failures that are known and accepted (AGENTS.md, "Test");
a pull request is fine when the failing set is exactly those. This reads the
log, groups results by test binary (`victory_gpu`, `replay`, ...) and fails on

- a failure that is not on the list,
- a test binary that ended without its `test result:` line (a crash),
- a log without any test binary.

A listed failure that now passes is reported, not failed: remove its line.

usage: test-results.py <known-failures file> <cargo test log>
"""

import os
import re
import sys
from pathlib import Path

RUNNING = re.compile(r"^\s+Running (?:\S+ )?\S+ \((?:.*[\\/])?(?P<bin>[^\\/]+?)-[0-9a-f]+(?:\.exe)?\)$")
RESULT = re.compile(r"^test (?P<name>\S+) \.\.\. (?P<status>ok|FAILED|ignored)")
STARTED = re.compile(r"^test (?P<name>\S+) \.\.\. ")
SUMMARY = re.compile(r"^test result: ")


def known(path: str) -> set[tuple[str, str]]:
    out = set()
    for line in Path(path).read_text().splitlines():
        line = line.split("#", 1)[0].strip()
        if line:
            binary, name = line.split()
            out.add((binary, name))
    return out


def main() -> int:
    expected = known(sys.argv[1])
    binaries: dict[str, dict] = {}
    cur = None
    for raw in Path(sys.argv[2]).read_text(errors="replace").splitlines():
        line = raw.rstrip("\r")
        m = RUNNING.match(line)
        if m:
            cur = binaries.setdefault(m["bin"], {"ok": 0, "ignored": 0, "failed": set(),
                                                 "last": None, "done": False})
            continue
        if cur is None:
            continue
        m = RESULT.match(line)
        if m:
            if m["status"] == "FAILED":
                cur["failed"].add(m["name"])
            else:
                cur[m["status"]] += 1
            cur["last"] = None
            continue
        m = STARTED.match(line)
        if m:
            cur["last"] = m["name"]
        if SUMMARY.match(line):
            cur["done"] = True

    errors = []
    rows = []
    if not binaries:
        errors.append("no test binary ran (did the build fail?)")
    for binary, r in sorted(binaries.items()):
        failed = {(binary, n) for n in r["failed"]}
        new = sorted(failed - expected)
        for _, name in new:
            errors.append(f"{binary}: {name} failed and is not a known failure")
        if not r["done"]:
            where = f" while `{r['last']}` ran" if r["last"] else ""
            errors.append(f"{binary}: the test binary ended without a result{where} (crash or abort)")
        rows.append(f"| `{binary}` | {r['ok']} | {len(failed)} ({len(failed) - len(new)} known) "
                    f"| {r['ignored']} | {'yes' if r['done'] else '**no**'} |")
    fixed = sorted(
        (b, n) for b, n in expected
        if b in binaries and binaries[b]["done"] and n not in binaries[b]["failed"]
    )
    notes = [f"{b}: {n} is listed as a known failure and passed (remove it from the list)"
             for b, n in fixed]

    for e in errors:
        print(f"::error title=Tests::{e}")
    for n in notes:
        print(f"::notice title=Tests::{n}")
    report = ["| Test binary | Passed | Failed | Ignored | Finished |", "|---|---|---|---|---|", *rows]
    if errors:
        report += ["", "**Not accepted:**", *[f"- {e}" for e in errors]]
    if notes:
        report += ["", *[f"- {n}" for n in notes]]
    print("\n".join(report))
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as f:
            f.write("## Test suites\n\n" + "\n".join(report) + "\n")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
