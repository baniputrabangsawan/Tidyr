#!/usr/bin/env python3
"""Fail on RustSec advisories that are not explicitly documented.

The gate reads `cargo audit --format json`, then refuses any advisory whose ID
is absent from `.cargo/audit-exceptions.json`. A new vulnerability therefore
fails CI even when an unrelated crate was already excused, and an exception that
no longer applies is reported so it can be deleted.
"""

import argparse
import json
import subprocess
import sys
from pathlib import Path

DEFAULT_EXCEPTIONS = Path(__file__).resolve().parent.parent / ".cargo" / "audit-exceptions.json"


def load_exceptions(path: Path) -> dict[str, dict]:
    data = json.loads(path.read_text(encoding="utf-8"))
    exceptions = {}
    for entry in data.get("exceptions", []):
        for field in ("id", "crate", "reason"):
            if not entry.get(field):
                raise ValueError(f"exception entry is missing {field!r}: {entry}")
        exceptions[entry["id"]] = entry
    return exceptions


def audit() -> dict:
    result = subprocess.run(
        ["cargo", "audit", "--format", "json"],
        capture_output=True,
        text=True,
        check=False,
    )
    if not result.stdout.strip():
        raise RuntimeError(f"cargo audit produced no report: {result.stderr.strip()}")
    return json.loads(result.stdout)


def check(report: dict, exceptions: dict[str, dict]) -> tuple[list[str], list[str]]:
    blocking: list[str] = []
    used: set[str] = set()
    for item in report.get("vulnerabilities", {}).get("list", []):
        advisory = item["advisory"]
        package = item["package"]
        identifier = advisory["id"]
        if identifier in exceptions:
            used.add(identifier)
            continue
        blocking.append(
            f"{package['name']} {package['version']} {identifier}: {advisory.get('title', '')}"
        )
    stale = sorted(set(exceptions) - used)
    return blocking, stale


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exceptions", type=Path, default=DEFAULT_EXCEPTIONS)
    parser.add_argument("--report", type=Path, help="read a saved cargo-audit JSON report")
    args = parser.parse_args()

    exceptions = load_exceptions(args.exceptions)
    report = json.loads(args.report.read_text(encoding="utf-8")) if args.report else audit()
    blocking, stale = check(report, exceptions)

    if stale:
        for identifier in stale:
            print(
                f"STALE EXCEPTION {identifier} ({exceptions[identifier]['crate']}): "
                "no longer reported, delete it",
                file=sys.stderr,
            )
    if blocking:
        for line in blocking:
            print(f"BLOCKING ADVISORY {line}", file=sys.stderr)
        return 1
    excused = len(exceptions) - len(stale)
    print(
        json.dumps(
            {
                "blocking": 0,
                "excused": excused,
                "stale": len(stale),
            },
            sort_keys=True,
        )
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
