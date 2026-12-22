"""Checks for the release body passed to actions-rust-release/publish."""

import re
import tomllib
import unittest
from pathlib import Path

from release_notes import release_notes

# The kinds of change in Keep a Changelog 1.1.0, as the release body heads them
CHANGE_KINDS = {
    f"## {kind}" for kind in ("Added", "Changed", "Deprecated", "Removed", "Fixed", "Security")
}


class ReleaseNotesTest(unittest.TestCase):
    def test_extracts_only_the_tagged_version_and_promotes_subheadings(self):
        changelog = "# Changelog\n\n## 0.3.0 (2026-01-01)\n\n### Features\n\n* New\n\n## 0.2.0\n\n### Fixes\n\n* Old\n"
        self.assertEqual("## Features\n\n* New\n", release_notes(changelog, "v0.3.0"))

    def test_package_version_has_only_its_own_changes(self):
        # The tag must match the package version (cd.yml), so this is the
        # section that a release of this commit publishes, whatever its
        # version. Its body ends before the next version's heading, and has
        # only Keep a Changelog's kinds of change as headings.
        root = Path(__file__).resolve().parents[2]
        changelog = (root / "CHANGELOG.md").read_text()
        version = tomllib.loads((root / "Cargo.toml").read_text())["package"]["version"]
        body = release_notes(changelog, f"v{version}")
        headings = re.findall(r"^#+ .*$", body, re.MULTILINE)
        self.assertTrue(headings, body)
        self.assertTrue(body.startswith(headings[0]), body)
        for heading in headings:
            self.assertIn(heading, CHANGE_KINDS)
        self.assertEqual(len(headings), len(set(headings)), headings)
        # Each line of the section is in the body, and nothing else is.
        section = changelog.split(f"## [{version}]", 1)[1].split("\n## ", 1)[0]
        self.assertEqual(body.count("\n- "), section.count("\n- "))

    def test_fails_for_a_missing_version(self):
        with self.assertRaisesRegex(ValueError, "found 0"):
            release_notes("# Changelog\n\n## 0.2.0\n\n* Existing\n", "v0.3.0")

    def test_accepts_versions_with_and_without_v_prefix(self):
        changelog = "# Changelog\n\n## 0.3.0\n\n* New\n"
        self.assertEqual("* New\n", release_notes(changelog, "v0.3.0"))
        self.assertEqual("* New\n", release_notes(changelog, "0.3.0"))


if __name__ == "__main__":
    unittest.main()
