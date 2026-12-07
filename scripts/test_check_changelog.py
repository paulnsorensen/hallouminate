import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from check_changelog import check, needs_entry  # noqa: E402

SCRIPT = Path(__file__).resolve().parent / "check_changelog.py"

BASE = """# Changelog

## [Unreleased](https://example.com/compare/v0.13.0...HEAD)

## [0.13.0](https://example.com/v0.13.0) - 2026-11-30

### Fixed

- Watch: retire the registrations of deleted roots
"""

WITH_ENTRY = BASE.replace(
    "...HEAD)\n\n",
    "...HEAD)\n\n### Added\n\n- Ground: a paths output mode\n\n",
)

ENTRY_IN_OLD_RELEASE = BASE.replace(
    "- Watch: retire", "- Ground: a paths output mode\n- Watch: retire"
)


class NeedsEntry(unittest.TestCase):
    def test_user_facing_types_need_an_entry(self):
        for title in [
            "feat: add paths mode",
            "fix(daemon): respawn after upgrade",
            "perf(search): cache embeddings",
            "refactor(ground)!: drop the chunk cap",
            "chore!: drop Node 20",
        ]:
            with self.subTest(title=title):
                self.assertTrue(needs_entry(title))

    def test_internal_types_and_non_conventional_titles_pass(self):
        for title in [
            "chore(deps): update zip",
            "docs(wiki): record the ground train",
            "ci: cut runner load",
            "test(oplog): read under a shared lock",
            "feature: not a conventional type",
            "Fix: capitalized type",
        ]:
            with self.subTest(title=title):
                self.assertFalse(needs_entry(title))


class Check(unittest.TestCase):
    def test_feat_without_entry_fails(self):
        self.assertIsNotNone(check("feat: add paths mode", BASE, BASE))

    def test_feat_with_entry_passes(self):
        self.assertIsNone(check("feat: add paths mode", BASE, WITH_ENTRY))

    def test_entry_under_a_released_version_fails(self):
        self.assertIsNotNone(check("fix: x", BASE, ENTRY_IN_OLD_RELEASE))

    def test_existing_unreleased_entry_does_not_count(self):
        self.assertIsNotNone(check("fix: x", WITH_ENTRY, WITH_ENTRY))

    def test_chore_without_entry_passes(self):
        self.assertIsNone(check("chore(deps): update zip", BASE, BASE))


class Cli(unittest.TestCase):
    def run_cli(self, title: str, head: str) -> subprocess.CompletedProcess:
        with tempfile.TemporaryDirectory() as tmp:
            base_path = Path(tmp) / "base.md"
            head_path = Path(tmp) / "head.md"
            base_path.write_text(BASE)
            head_path.write_text(head)
            return subprocess.run(
                [sys.executable, str(SCRIPT), title, str(base_path), str(head_path)],
                capture_output=True,
                text=True,
            )

    def test_exit_status_and_annotation(self):
        failed = self.run_cli("feat: x", BASE)
        self.assertEqual(failed.returncode, 1)
        self.assertIn("::error file=CHANGELOG.md::", failed.stdout)
        self.assertEqual(self.run_cli("feat: x", WITH_ENTRY).returncode, 0)


class RealChangelog(unittest.TestCase):
    def test_repository_changelog_has_an_unreleased_heading(self):
        changelog = (Path(__file__).resolve().parents[1] / "CHANGELOG.md").read_text()
        self.assertIn("\n## [Unreleased]", changelog)


if __name__ == "__main__":
    unittest.main()
