"""Regression cases for the advisory gate; no network or real audit needed."""

import unittest
from pathlib import Path

from check_audit import check, load_exceptions

EXCEPTIONS = Path(__file__).resolve().parent.parent / ".cargo" / "audit-exceptions.json"


def report(*entries):
    return {
        "vulnerabilities": {
            "list": [
                {
                    "advisory": {"id": identifier, "title": "test"},
                    "package": {"name": name, "version": "1.0.0"},
                }
                for identifier, name in entries
            ]
        }
    }


class AuditGateTests(unittest.TestCase):
    def test_documented_advisories_do_not_block(self):
        exceptions = load_exceptions(EXCEPTIONS)
        blocking, stale = check(report(("RUSTSEC-2026-0459", "libsqlite3-sys")), exceptions)
        self.assertEqual(blocking, [])
        self.assertIn("RUSTSEC-2026-0367", stale, "unused exceptions are reported")

    def test_a_new_undocumented_advisory_blocks_even_with_others_excused(self):
        exceptions = load_exceptions(EXCEPTIONS)
        blocking, _ = check(
            report(
                ("RUSTSEC-2026-0459", "libsqlite3-sys"),
                ("RUSTSEC-2099-0001", "some-new-crate"),
            ),
            exceptions,
        )
        self.assertEqual(len(blocking), 1)
        self.assertIn("RUSTSEC-2099-0001", blocking[0])
        self.assertIn("some-new-crate", blocking[0])

    def test_every_exception_states_a_reason_and_its_crate(self):
        data = load_exceptions(EXCEPTIONS)
        self.assertTrue(data, "the gate must have documented exceptions")
        for identifier, entry in data.items():
            self.assertTrue(entry["reason"].strip(), identifier)
            self.assertTrue(entry["crate"].strip(), identifier)

    def test_core_crates_are_never_excused(self):
        data = load_exceptions(EXCEPTIONS)
        for core in ("tidyr-core", "blake3", "rusqlite", "walkdir", "serde"):
            for identifier, entry in data.items():
                self.assertNotEqual(
                    entry["crate"],
                    core,
                    f"{core} is shipped code and may not be excused ({identifier})",
                )


if __name__ == "__main__":
    unittest.main()
