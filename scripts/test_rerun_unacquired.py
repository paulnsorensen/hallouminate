import copy
import io
import json
import os
import subprocess
import sys
import unittest
from contextlib import redirect_stdout
from datetime import datetime
from pathlib import Path
from textwrap import dedent
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

import rerun_unacquired as subject  # noqa: E402

ROOT = Path(__file__).resolve().parents[1]
RUNS = json.loads((ROOT / "scripts/testdata/unacquired_runs.json").read_text())
REPO = "paulnsorensen/hallouminate"
HEAD = "3a71fdb58edf059b7bb83f71eddf1641f358a7e1"
PREPARE = "Guard retries and prepare nightly release"
NIGHTLY = (ROOT / subject.NIGHTLY).read_text()


def recorded(run_id: str) -> dict:
    return copy.deepcopy(RUNS[run_id])


def decide(record: dict, head: str = HEAD, newest: int = 573) -> subject.Decision:
    annotations = {int(key): value for key, value in record["annotations"].items()}
    return subject.decide(
        record["run"], record["jobs"], annotations, REPO, head, newest
    )


class Decide(unittest.TestCase):
    def test_ci_lost_jobs_and_their_gate_rerun_the_failed_jobs(self):
        self.assertEqual(decide(recorded("52317384153")).action, subject.RERUN_FAILED)

    def test_nightly_at_the_head_of_main_reruns_all_jobs(self):
        self.assertEqual(decide(recorded("52263605197")).action, subject.RERUN_ALL)

    def test_nightly_behind_the_head_of_main_is_skipped(self):
        decision = decide(recorded("52248321009"), newest=572)
        self.assertEqual(decision.action, subject.SKIP)
        self.assertIn("head of main", decision.reason)

    def test_nightly_with_a_newer_run_is_skipped(self):
        decision = decide(recorded("52263605197"), newest=574)
        self.assertEqual(decision.action, subject.SKIP)
        self.assertIn("newer", decision.reason)

    def test_real_test_failure_is_skipped(self):
        self.assertEqual(decide(recorded("46208744590")).action, subject.SKIP)

    def test_lost_jobs_beside_a_real_failure_are_skipped(self):
        decision = decide(recorded("51062068649"))
        self.assertEqual(decision.action, subject.SKIP)
        self.assertIn("build & test (macos-latest)", decision.reason)

    def test_third_attempt_stops(self):
        record = recorded("52317384153")
        record["run"]["run_attempt"] = 2
        self.assertEqual(decide(record).action, subject.RERUN_FAILED)
        record["run"]["run_attempt"] = 3
        self.assertEqual(decide(record).action, subject.LIMIT)

    def test_cancelled_job_without_the_annotation_is_a_real_failure(self):
        record = recorded("52263605197")
        record["annotations"] = {}
        self.assertEqual(decide(record).action, subject.SKIP)

    def test_cancelled_job_that_had_a_runner_is_a_real_failure(self):
        record = recorded("52263605197")
        record["jobs"][0]["runner_id"] = 7
        self.assertEqual(decide(record).action, subject.SKIP)

    def test_gate_failure_without_a_lost_job_is_a_real_failure(self):
        record = recorded("52317384153")
        record["jobs"] = record["jobs"][-1:]
        self.assertEqual(decide(record).action, subject.SKIP)

    def test_gate_that_failed_in_another_step_is_a_real_failure(self):
        record = recorded("52317384153")
        record["jobs"][-1]["steps"][0]["conclusion"] = "failure"
        self.assertEqual(decide(record).action, subject.SKIP)

    def test_runs_outside_the_covered_set_are_skipped(self):
        for field, value in [
            ("path", ".github/workflows/release.yml"),
            ("event", "pull_request"),
            ("head_branch", "v1.0.0"),
            ("head_repository", {"full_name": "fork/hallouminate"}),
            ("status", "in_progress"),
            ("conclusion", "success"),
        ]:
            with self.subTest(field=field):
                record = recorded("52317384153")
                record["run"][field] = value
                self.assertEqual(decide(record).action, subject.SKIP)
        self.assertEqual(decide(recorded("52300836253")).action, subject.SKIP)


class FakeGitHub:
    def __init__(self, *run_ids: str):
        self.records = {run_id: recorded(run_id) for run_id in run_ids}
        for record in self.records.values():
            if record["run"]["path"] == subject.NIGHTLY:
                record["jobs"].append({"name": PREPARE, "conclusion": "success"})
        self.posts = []
        self.cutoffs = {}

    def get(self, path: str, paginate: bool = False, **params):
        parts = path.split("/")
        if path.endswith("/git/ref/heads/main"):
            return {"object": {"sha": HEAD}}
        if path.endswith("/annotations"):
            for record in self.records.values():
                if parts[-2] in record["annotations"]:
                    return record["annotations"][parts[-2]]
            return []
        if path.endswith("/jobs"):
            return [{"jobs": self.records[parts[-4]]["jobs"]}]
        if path.endswith("/runs"):
            workflow = parts[-2]
            runs = [
                record["run"]
                for record in self.records.values()
                if record["run"]["path"].endswith(workflow)
            ]
            if paginate:
                created = self.cutoffs[workflow] = params["created"]
                since = created.removeprefix(">=")
                runs = [run for run in runs if run.get("created_at", since) >= since]
            page = {"workflow_runs": runs}
            return [page] if paginate else page
        return self.records[parts[-1]]["run"]

    def post(self, path: str):
        self.posts.append(path)


def run_main(github: FakeGitHub, *args: str) -> tuple[int, str]:
    output = io.StringIO()
    with redirect_stdout(output):
        code = subject.main([*args], github, {"GITHUB_REPOSITORY": REPO})
    return code, output.getvalue()


class Main(unittest.TestCase):
    def test_sweep_calls_the_matching_rerun_endpoint(self):
        github = FakeGitHub("52317384153", "52263605197", "51062068649")
        code, output = run_main(github)
        self.assertEqual(code, 0)
        self.assertEqual(
            github.posts,
            [
                f"repos/{REPO}/actions/runs/52317384153/rerun-failed-jobs",
                f"repos/{REPO}/actions/runs/52263605197/rerun",
            ],
        )
        self.assertIn("51062068649", output)

    @patch.object(subject, "datetime")
    def test_sweep_respects_the_age_cutoff_for_both_workflows(self, clock):
        clock.now.return_value = datetime.fromisoformat("2026-12-29T10:15:30Z")
        for args, cutoff, before in [
            ([], "2026-12-28T10:15:30Z", "2026-12-28T10:15:29Z"),
            (["--hours", "3"], "2026-12-29T07:15:30Z", "2026-12-29T07:15:29Z"),
        ]:
            for recent, old, endpoint in [
                ("52317384153", "52263605197", "rerun-failed-jobs"),
                ("52263605197", "52317384153", "rerun"),
            ]:
                with self.subTest(args=args, recent=recent):
                    github = FakeGitHub(recent, old)
                    github.records[recent]["run"]["created_at"] = cutoff
                    github.records[old]["run"]["created_at"] = before
                    code, output = run_main(github, *args)
                    self.assertEqual(code, 0, output)
                    path = f"repos/{REPO}/actions/runs/{recent}/{endpoint}"
                    self.assertEqual(github.posts, [path])
                    self.assertEqual(
                        github.cutoffs,
                        {"ci.yml": f">={cutoff}", "nightly.yml": f">={cutoff}"},
                    )

    def test_sweep_skips_an_unguarded_nightly_even_at_main_head(self):
        github = FakeGitHub("52263605197")
        github.records["52263605197"]["jobs"][-1]["name"] = "prepare-release"
        code, output = run_main(github)
        self.assertEqual(code, 0)
        self.assertEqual(github.posts, [])
        self.assertIn("retry guard", output)

    def test_dry_run_reruns_nothing(self):
        github = FakeGitHub("52317384153", "52263605197")
        code, output = run_main(
            github, "--dry-run", "--run-id", "52317384153", "--run-id", "52263605197"
        )
        self.assertEqual(code, 0)
        self.assertEqual(github.posts, [])
        self.assertIn("would rerun failed jobs", output)
        self.assertIn("would rerun all jobs", output)

    def test_a_run_with_a_newer_attempt_is_not_rerun(self):
        class RerunByHand(FakeGitHub):
            def get(self, path: str, paginate: bool = False, **params):
                result = super().get(path, paginate, **params)
                if path.endswith("/runs/52317384153"):
                    result = {**result, "run_attempt": result["run_attempt"] + 1}
                return result

        github = RerunByHand("52317384153")
        code, output = run_main(github)
        self.assertEqual(code, 0)
        self.assertEqual(github.posts, [])
        self.assertIn("a newer attempt exists", output)

    def test_a_refused_rerun_fails_the_sweep_after_the_other_runs(self):
        class Refusing(FakeGitHub):
            def post(self, path: str):
                super().post(path)
                if len(self.posts) == 1:
                    raise subject.GitHubError("HTTP 403")

        github = Refusing("52317384153", "52263605197")
        code, output = run_main(github)
        self.assertEqual(code, 1)
        self.assertEqual(len(github.posts), 2)
        self.assertIn("HTTP 403", output)

    def test_a_failed_run_list_is_reported(self):
        class Unavailable(FakeGitHub):
            def get(self, path: str, paginate: bool = False, **params):
                raise subject.GitHubError("HTTP 502")

        code, output = run_main(Unavailable())
        self.assertEqual(code, 1)
        self.assertIn("run list: error (HTTP 502)", output)
        self.assertNotIn("No failed or cancelled run", output)


def prepare_release(
    *,
    sha: str = HEAD,
    number: int = 573,
    attempt: int = 2,
    head: str = HEAD,
    newest: int | None = 573,
    ref: str = "refs/heads/main",
) -> subprocess.CompletedProcess[str]:
    step = NIGHTLY.split("      - name: Upsert nightly prerelease\n")[1]
    script = step.split("        run: |\n")[1].split("\n  build:")[0]
    # Run the workflow's shell, recording writes instead of calling GitHub.
    api = """
    gh() {
        if [[ "$*" == "api repos/$GITHUB_REPOSITORY/git/ref/heads/main --jq .object.sha" ]]; then
            echo "$HEAD_SHA"
        else
            echo "$*"
        fi
    }
    curl() {
        [[ "$*" == *"/actions/workflows/nightly.yml/runs"* ]] || return 1
        echo "$RUNS"
    }
    """
    return subprocess.run(
        ["bash", "-c", dedent(api) + dedent(script)],
        env={
            "PATH": os.environ["PATH"],
            "GITHUB_API_URL": "https://api.github.invalid",
            "GITHUB_REPOSITORY": REPO,
            "GITHUB_REF": ref,
            "GITHUB_OUTPUT": "/dev/stdout",
            "GITHUB_SHA": sha,
            "GITHUB_RUN_NUMBER": str(number),
            "GITHUB_RUN_ATTEMPT": str(attempt),
            "NIGHTLY_TAG": "nightly",
            "HEAD_SHA": head,
            "RUNS": json.dumps({"workflow_runs": [{"run_number": newest}]}),
        },
        check=False,
        text=True,
        capture_output=True,
    )


class Workflows(unittest.TestCase):
    def test_the_gate_names_still_match_ci(self):
        ci = (ROOT / subject.CI).read_text()
        job, step = subject.GATES[subject.CI]
        self.assertIn(f"\n    name: {job}\n", ci)
        self.assertIn(f"- name: {step}\n", ci)

    def test_newer_nightly_publishes_between_selection_and_retry_admission(self):
        class PushBeforePost(FakeGitHub):
            def post(self, path):
                self.head = "b" * 40
                self.newest = 574
                super().post(path)

        github = PushBeforePost("52263605197")
        code, output = run_main(github)
        self.assertEqual(code, 0, output)
        self.assertEqual(github.posts, [f"repos/{REPO}/actions/runs/52263605197/rerun"])

        # B holds the concurrency slot. A's queued retry is admitted only after B.
        b = prepare_release(sha=github.head, number=github.newest, attempt=1)
        self.assertEqual(b.returncode, 0, b.stderr)
        self.assertIn(f"sha={github.head}", b.stdout)
        self.assertIn("release edit nightly", b.stdout)
        a = prepare_release(head=github.head, newest=github.newest)
        self.assertEqual(a.returncode, 0, a.stderr)
        self.assertEqual(a.stdout.strip(), "Skipping stale nightly retry.")

    def test_retry_requires_both_current_sha_and_latest_run_number(self):
        for state in [{"head": "b" * 40}, {"newest": 574}]:
            with self.subTest(state=state):
                result = prepare_release(**state)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.strip(), "Skipping stale nightly retry.")

    def test_missing_latest_run_fails_before_writes(self):
        result = prepare_release(newest=None)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "")

    def test_current_retry_and_ordinary_and_manual_runs_can_publish(self):
        for state in [
            {},
            {"attempt": 1, "head": "b" * 40},
            {"ref": "refs/heads/other", "newest": 574},
        ]:
            with self.subTest(state=state):
                result = prepare_release(**state)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn(f"sha={HEAD}", result.stdout)
                self.assertIn(f"publish={state.get('attempt', 2)}", result.stdout)

    def test_stale_retry_cannot_upload_or_publish(self):
        self.assertIn(
            "concurrency:\n  group: nightly-${{ github.ref }}\n  cancel-in-progress: false",
            NIGHTLY,
        )
        self.assertIn(f"  prepare-release:\n    name: {PREPARE}\n", NIGHTLY)
        self.assertIn("      publish: ${{ steps.prepare.outputs.publish }}", NIGHTLY)
        self.assertIn(
            "      - name: Upsert nightly prerelease\n        id: prepare", NIGHTLY
        )
        self.assertIn(
            "  build:\n    needs: prepare-release\n    if: needs.prepare-release.outputs.publish != ''",
            NIGHTLY,
        )
        self.assertIn(
            "  publish-and-smoke:\n    needs: [prepare-release, build]\n", NIGHTLY
        )

    def test_rerun_of_failed_jobs_only_stops_before_every_write(self):
        writers = NIGHTLY.split("\n  build:\n")[1].split("\n  publish-and-smoke:\n")
        self.assertEqual(len(writers), 2)
        for job in writers:
            first = job.split("    steps:\n")[1].split("\n      - uses:")[0]
            self.assertIn(
                "PREPARED_ATTEMPT: ${{ needs.prepare-release.outputs.publish }}", first
            )
            script = dedent(first.split("        run: |\n")[1])
            for prepared, code in [("1", 1), ("2", 0)]:
                with self.subTest(prepared=prepared):
                    result = subprocess.run(
                        ["bash", "-c", script],
                        env={"PREPARED_ATTEMPT": prepared, "GITHUB_RUN_ATTEMPT": "2"},
                        check=False,
                        text=True,
                        capture_output=True,
                    )
                    self.assertEqual(result.returncode, code, result.stdout)


if __name__ == "__main__":
    unittest.main()
