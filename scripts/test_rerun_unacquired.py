import copy
import io
import json
import sys
import unittest
from contextlib import redirect_stdout
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import rerun_unacquired as subject  # noqa: E402

ROOT = Path(__file__).resolve().parents[1]
RUNS = json.loads((ROOT / "scripts/testdata/unacquired_runs.json").read_text())
REPO = "paulnsorensen/hallouminate"
HEAD = "3a71fdb58edf059b7bb83f71eddf1641f358a7e1"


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
        self.posts = []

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


class Workflows(unittest.TestCase):
    def test_the_gate_names_still_match_ci(self):
        ci = (ROOT / subject.CI).read_text()
        job, step = subject.GATES[subject.CI]
        self.assertIn(f"\n    name: {job}\n", ci)
        self.assertIn(f"- name: {step}\n", ci)


if __name__ == "__main__":
    unittest.main()
