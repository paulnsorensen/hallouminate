import io
import os
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile
import unittest


WORKFLOW = Path(__file__).resolve().parents[1] / ".github/workflows/release.yml"
TARGET = "x86_64-unknown-linux-gnu"
OTHER = "aarch64-unknown-linux-gnu"


def guard_script() -> str:
    lines = WORKFLOW.read_text().splitlines()
    start = lines.index("      - name: Guard release channel")
    run = lines.index("        run: |", start) + 1
    assert lines[start:run].count("          HALLOUMINATE_GUARD_TARGET: ${{ join(matrix.targets, ' ') }}") == 1
    end = next(
        index for index in range(run, len(lines))
        if lines[index].startswith("      - ")
    )
    script = "\n".join(line[10:] for line in lines[run:end])
    return script


PWSH_STEP = "      - name: Smoke-test the Windows release archive and guard its channel"
BASH_STEP = "      - name: Guard release channel"
WINDOWS_ZIP = "target/distrib/hallouminate-x86_64-pc-windows-msvc.zip"


def step_lines(header: str) -> list[str]:
    lines = WORKFLOW.read_text().splitlines()
    start = lines.index(header)
    end = next(
        index for index in range(start + 1, len(lines))
        if lines[index].startswith("      - ")
    )
    return lines[start:end]


def pwsh_run_lines() -> list[str]:
    lines = step_lines(PWSH_STEP)
    run = lines.index("        run: |") + 1
    return [line.strip() for line in lines[run:]]


def pwsh_channel_pattern() -> re.Pattern[str]:
    matches = [
        found.group(1)
        for line in pwsh_run_lines()
        for found in [re.fullmatch(r"if \(\$version -notmatch '(.*)'\) \{", line)]
        if found
    ]
    assert len(matches) == 1, matches
    return re.compile(matches[0], re.IGNORECASE)


def archive(
    root: Path, target: str, channel: str, binary_names: tuple[str, ...] = ("hallouminate",)
) -> Path:
    path = root / "target/distrib" / f"hallouminate-{target}.tar.xz"
    path.parent.mkdir(parents=True, exist_ok=True)
    binary = (
        "#!/bin/sh\n"
        f"printf '%s\\n' '{target}' >> \"$INVOCATIONS\"\n"
        f"printf 'hallouminate 1.0.0 ({channel})\\n'\n"
    ).encode()
    with tarfile.open(path, "w:xz") as tar:
        for name in binary_names:
            info = tarfile.TarInfo(f"hallouminate-{target}/{name}")
            info.mode = 0o755
            info.size = len(binary)
            tar.addfile(info, io.BytesIO(binary))
    return path


class ReleaseChannelGuardTests(unittest.TestCase):
    def run_guard(self, root: Path, targets: str = TARGET) -> tuple[subprocess.CompletedProcess[str], list[str]]:
        marker = root / "invocations"
        result = subprocess.run(
            ["bash", "-c", guard_script()],
            cwd=root,
            env={**os.environ, "INVOCATIONS": str(marker), "HALLOUMINATE_GUARD_TARGET": targets},
            capture_output=True,
            text=True,
        )
        calls = marker.read_text().splitlines() if marker.exists() else []
        return result, calls

    def test_uses_only_own_archive_in_mixed_artifacts(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            _ = archive(root, OTHER, "stable")
            _ = archive(root, TARGET, "dev")
            result, calls = self.run_guard(root)
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertEqual(calls, [TARGET])
            self.assertIn("expected the stable channel", result.stdout)

    def test_accepts_own_stable_archive_in_mixed_artifacts(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            _ = archive(root, OTHER, "dev")
            _ = archive(root, TARGET, "stable")
            result, calls = self.run_guard(root)
            self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
            self.assertEqual(calls, [TARGET])
            self.assertIn("hallouminate 1.0.0 (stable)", result.stdout)

    def test_missing_or_corrupt_own_archive_fails_without_fallback(self) -> None:
        for corrupt in (False, True):
            with self.subTest(corrupt=corrupt), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                _ = archive(root, OTHER, "stable")
                if corrupt:
                    own = root / "target/distrib" / f"hallouminate-{TARGET}.tar.xz"
                    _ = own.write_bytes(b"not an xz archive")
                result, calls = self.run_guard(root)
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertEqual(calls, [])

    def test_multiple_targets_fail_closed(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            _ = archive(root, OTHER, "stable")
            _ = archive(root, TARGET, "stable")
            result, calls = self.run_guard(root, f"{TARGET} {OTHER}")
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertEqual(calls, [])

    def test_invalid_target_cannot_run_a_binary(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            _ = archive(root, TARGET, "stable")
            result, calls = self.run_guard(root, f"{TARGET}; $(touch injected)")
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertEqual(calls, [])
            self.assertFalse((root / "injected").exists())

    def test_missing_or_ambiguous_binary_fails_closed(self) -> None:
        for binary_names in ((), ("hallouminate", "nested/hallouminate")):
            with self.subTest(binary_names=binary_names), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                _ = archive(root, TARGET, "stable", binary_names)
                result, calls = self.run_guard(root)
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertEqual(calls, [])
                self.assertIn("expected one hallouminate binary", result.stderr)


class WindowsSmokeStepTests(unittest.TestCase):
    def test_runs_only_on_windows_and_bash_guard_skips_windows(self) -> None:
        pwsh = step_lines(PWSH_STEP)
        bash = step_lines(BASH_STEP)
        self.assertIn("        if: runner.os == 'Windows'", pwsh)
        self.assertIn("        shell: pwsh", pwsh)
        self.assertIn("        if: runner.os != 'Windows'", bash)

    def test_expands_the_windows_zip_into_a_scratch_directory(self) -> None:
        run = pwsh_run_lines()
        self.assertIn(
            f"Expand-Archive -LiteralPath {WINDOWS_ZIP} -DestinationPath $destination -Force",
            run,
        )
        self.assertIn("$destination = Join-Path $env:RUNNER_TEMP 'hallouminate-release-smoke'", run)

    def test_runs_the_binary_at_the_flat_zip_root_and_checks_its_exit(self) -> None:
        run = pwsh_run_lines()
        self.assertIn(
            "$version = & (Join-Path $destination 'hallouminate.exe') --version", run
        )
        self.assertIn(
            "if ($LASTEXITCODE -ne 0) { throw 'hallouminate.exe --version failed' }", run
        )
        self.assertLess(
            run.index("if ($LASTEXITCODE -ne 0) { throw 'hallouminate.exe --version failed' }"),
            next(index for index, line in enumerate(run) if "-notmatch" in line),
        )

    def test_channel_pattern_accepts_only_the_stable_channel(self) -> None:
        pattern = pwsh_channel_pattern()
        self.assertIsNotNone(pattern.search("hallouminate 1.0.0 (stable)"))
        for version in (
            "hallouminate 1.0.0 (dev)",
            "hallouminate 1.0.0 (unstable)",
            "hallouminate 1.0.0 (stable) extra",
            "hallouminate 1.0.0",
        ):
            with self.subTest(version=version):
                self.assertIsNone(pattern.search(version))

    def test_a_channel_mismatch_throws(self) -> None:
        run = pwsh_run_lines()
        guard = next(index for index, line in enumerate(run) if "-notmatch" in line)
        self.assertEqual(
            run[guard + 1],
            "throw \"release binary reports '$version', expected the stable channel\"",
        )
        self.assertEqual(run[guard + 2], "}")


if __name__ == "__main__":
    _ = unittest.main()
