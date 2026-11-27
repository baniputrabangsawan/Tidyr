"""Regression cases for the release gate; all artifacts are disposable."""

import tempfile
import unittest
from pathlib import Path
from zipfile import ZipFile

from check_size import check_artifact


class ReleaseBudgetTests(unittest.TestCase):
    def test_oversized_artifact_fails_even_with_valid_abi(self):
        with tempfile.TemporaryDirectory() as directory:
            apk = Path(directory) / "release.apk"
            with ZipFile(apk, "w") as archive:
                archive.writestr("lib/arm64-v8a/libtidyr_lib.so", b"native")
            with self.assertRaises(ValueError):
                check_artifact(apk, apk.stat().st_size - 1, True)

    def test_unrequested_abi_or_missing_library_fails(self):
        with tempfile.TemporaryDirectory() as directory:
            apk = Path(directory) / "release.apk"
            for entries in (
                {"lib/arm64-v8a/libtidyr_lib.so": b"a", "lib/armeabi-v7a/libtidyr_lib.so": b"b"},
                {"lib/arm64-v8a/libother.so": b"a"},
            ):
                with ZipFile(apk, "w") as archive:
                    for name, payload in entries.items():
                        archive.writestr(name, payload)
                with self.assertRaises(ValueError):
                    check_artifact(apk, 1_000_000, True)

    def test_apk_and_aab_layouts_report_exact_size_at_budget_boundary(self):
        with tempfile.TemporaryDirectory() as directory:
            for prefix in ("", "base/"):
                artifact = Path(directory) / ("release.aab" if prefix else "release.apk")
                with ZipFile(artifact, "w") as archive:
                    archive.writestr(f"{prefix}lib/arm64-v8a/libtidyr_lib.so", b"native")
                size = artifact.stat().st_size
                report = check_artifact(artifact, size, True)
                self.assertEqual(report["bytes"], size)
                self.assertEqual(report["abis"], ["arm64-v8a"])


if __name__ == "__main__":
    unittest.main()
