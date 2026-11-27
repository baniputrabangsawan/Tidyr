#!/usr/bin/env python3
"""Enforce an explicit release artifact budget, without rebuilding anything."""

import argparse
import json
import sys
from pathlib import Path
from zipfile import BadZipFile, ZipFile


def check_artifact(path: Path, maximum: int, arm64_only: bool) -> dict:
    if maximum <= 0:
        raise ValueError("The agreed byte budget must be positive")
    if not path.is_file():
        raise ValueError(f"Release artifact is missing: {path}")
    size = path.stat().st_size
    if size > maximum:
        raise ValueError(f"Release artifact is {size} bytes; budget is {maximum} bytes")
    result = {"artifact": str(path), "bytes": size, "budget_bytes": maximum}
    if arm64_only:
        try:
            with ZipFile(path) as archive:
                libraries = [name for name in archive.namelist() if name.endswith(".so")]
                abis = set()
                for name in libraries:
                    parts = name.split("/")
                    if "lib" in parts:
                        index = parts.index("lib")
                        if index + 1 < len(parts):
                            abis.add(parts[index + 1])
                if abis != {"arm64-v8a"}:
                    raise ValueError(f"Expected arm64-v8a only; found {sorted(abis)}")
                if not any(name.endswith("/libtidyr_lib.so") for name in libraries):
                    raise ValueError("Tidyr's native library is missing")
                result["abis"] = sorted(abis)
        except BadZipFile as error:
            raise ValueError("APK/AAB is not a valid ZIP archive") from error
    return result


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("artifact", type=Path)
    parser.add_argument("--max-bytes", type=int, required=True)
    parser.add_argument("--arm64-only", action="store_true")
    args = parser.parse_args()
    try:
        result = check_artifact(args.artifact, args.max_bytes, args.arm64_only)
    except (OSError, ValueError) as error:
        print(f"SIZE_GATE_FAILED: {error}", file=sys.stderr)
        return 1
    print(json.dumps(result, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
