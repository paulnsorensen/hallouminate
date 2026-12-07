"""Require a CHANGELOG [Unreleased] entry on a user-facing pull request.

A PR whose Conventional Commits title has the type feat, fix, or perf, or
marks a breaking change with `!`, must add at least one bullet under the
`## [Unreleased]` heading of CHANGELOG.md. Other types pass.

Usage: check_changelog.py TITLE BASE_CHANGELOG HEAD_CHANGELOG
"""

import re
import sys
from pathlib import Path

TITLE = re.compile(r"^(?P<type>[a-z]+)(\([^)]*\))?(?P<breaking>!)?: ")
USER_FACING = {"feat", "fix", "perf"}


def needs_entry(title: str) -> bool:
    match = TITLE.match(title)
    if match is None:
        return False
    return match["type"] in USER_FACING or match["breaking"] is not None


def unreleased_bullets(changelog: str) -> set[str]:
    bullets = set()
    inside = False
    for line in changelog.splitlines():
        if line.startswith("## "):
            inside = line.startswith("## [Unreleased]")
            continue
        if inside and line.lstrip().startswith("- "):
            bullets.add(line.strip())
    return bullets


def check(title: str, base: str, head: str) -> str | None:
    """Return an error message, or None when the PR passes."""
    if not needs_entry(title):
        return None
    if unreleased_bullets(head) - unreleased_bullets(base):
        return None
    return (
        "This PR changes user-facing behavior, so it must add a bullet under "
        "'## [Unreleased]' in CHANGELOG.md. Use the Added, Changed, Fixed, "
        "Security, or Upgrade notes subsection. If the change has no "
        "user-facing effect, add the 'no-changelog' label."
    )


def main(argv: list[str]) -> int:
    if len(argv) != 4:
        print(__doc__, file=sys.stderr)
        return 2
    title, base_path, head_path = argv[1:]
    error = check(title, Path(base_path).read_text(), Path(head_path).read_text())
    if error is None:
        print("ok: changelog requirement met")
        return 0
    print(f"::error file=CHANGELOG.md::{error}")
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
