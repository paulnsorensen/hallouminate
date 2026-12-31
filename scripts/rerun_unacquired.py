"""Rerun CI and nightly runs on main that failed only because no runner took a job.

GitHub sometimes never assigns a hosted runner to a job. The job ends as
`cancelled` with no runner, no steps, and a fixed annotation. A run is rerun
only when every unsuccessful job is such a job, or is the CI gate that failed
because of one.

Usage: rerun_unacquired.py [--dry-run] [--hours N] [--run-id ID]...

Without --run-id it checks the runs of the last N hours. It calls GitHub with
`gh api`, reads GITHUB_REPOSITORY, and appends to GITHUB_STEP_SUMMARY.
"""

import argparse
import json
import os
import subprocess
import sys
from datetime import datetime, timedelta, timezone
from typing import NamedTuple

ANNOTATION = (
    "The job was not acquired by Runner of type hosted even after multiple attempts"
)
CI = ".github/workflows/ci.yml"
NIGHTLY = ".github/workflows/nightly.yml"
NIGHTLY_INSTALL = "Install published nightly on Ubuntu"
WORKFLOWS = {CI: "CI", NIGHTLY: "Nightly (main)"}
EVENTS = {"push", "schedule", "workflow_dispatch"}
# Workflow path -> the job that only repeats the result of other jobs, and the
# step in it that does so.
GATES = {CI: ("build & test", "Require all gated jobs to pass")}
MAX_ATTEMPTS = 3

RERUN_FAILED = "rerun failed jobs"
RERUN_ALL = "rerun all jobs"
SKIP = "skipped"
LIMIT = "attempt limit reached"
ENDPOINTS = {RERUN_FAILED: "rerun-failed-jobs", RERUN_ALL: "rerun"}


class Decision(NamedTuple):
    action: str
    reason: str


class GitHubError(Exception):
    pass


class GitHub:
    def get(self, path: str, paginate: bool = False, **params):
        """Return the decoded response, or a list of pages when paginating."""
        args = ["-X", "GET", path]
        for key, value in params.items():
            args += ["-f", f"{key}={value}"]
        if paginate:
            args += ["--paginate", "--slurp"]
        return json.loads(self._gh(args))

    def post(self, path: str) -> None:
        self._gh(["-X", "POST", path])

    def _gh(self, args: list[str]) -> str:
        result = subprocess.run(["gh", "api", *args], capture_output=True, text=True)
        if result.returncode != 0:
            raise GitHubError(result.stderr.strip())
        return result.stdout


def workflow_path(run: dict) -> str:
    return run["path"].split("@")[0]


def out_of_scope(run: dict, repo: str) -> str | None:
    """Return why this run is never rerun, or None when it is covered."""
    if workflow_path(run) not in WORKFLOWS:
        return "this workflow is not covered"
    if (
        run["head_branch"] != "main"
        or run["event"] not in EVENTS
        or (run["head_repository"] or {}).get("full_name") != repo
    ):
        return "not a run of main"
    if run["status"] != "completed":
        return "the run is not completed"
    if run["conclusion"] not in ("failure", "cancelled"):
        return f"the run concluded {run['conclusion']}"
    return None


def may_be_unacquired(job: dict) -> bool:
    return (
        job["conclusion"] == "cancelled" and not job["runner_id"] and not job["steps"]
    )


def was_never_acquired(job: dict, annotations: list[dict]) -> bool:
    return may_be_unacquired(job) and any(
        note["message"] == ANNOTATION for note in annotations
    )


def is_gate_failure(path: str, job: dict) -> bool:
    if path not in GATES:
        return False
    name, step = GATES[path]
    failed = [
        item["name"]
        for item in job["steps"]
        if item["conclusion"] not in ("success", "skipped")
    ]
    return job["name"] == name and job["conclusion"] == "failure" and failed == [step]


def quoted(names: list[str]) -> str:
    return ", ".join("`" + " ".join(name.replace("`", "").split()) + "`" for name in names)


def decide(
    run: dict,
    jobs: list[dict],
    annotations: dict[int, list[dict]],
    repo: str,
    head_sha: str | None,
    newest_nightly: int | None,
) -> Decision:
    """Choose what to do with one run.

    `head_sha` and `newest_nightly` (the highest nightly run number) are used
    only for a nightly run.
    """
    reason = out_of_scope(run, repo)
    if reason:
        return Decision(SKIP, reason)
    path = workflow_path(run)

    lost, other = [], []
    for job in jobs:
        if job["conclusion"] in ("success", "skipped", "neutral"):
            continue
        if was_never_acquired(job, annotations.get(job["id"], [])):
            lost.append(job["name"])
        else:
            other.append(job)
    if not lost:
        return Decision(SKIP, "no job was lost to runner acquisition")
    real = [job["name"] for job in other if not is_gate_failure(path, job)]
    if real:
        return Decision(SKIP, f"other failures: {quoted(real)}")
    if run["run_attempt"] >= MAX_ATTEMPTS:
        return Decision(LIMIT, f"{MAX_ATTEMPTS} attempts; lost: {quoted(lost)}")

    if path != NIGHTLY:
        return Decision(RERUN_FAILED, f"lost: {quoted(lost)}")
    # A nightly moves the rolling tag and publishes. An older one must not run
    # after a newer one, and a rerun can replace a waiting run of its group.
    if run["head_sha"] != head_sha:
        return Decision(SKIP, "its commit is no longer the head of main")
    if run["run_number"] < newest_nightly:
        return Decision(SKIP, "a newer nightly run exists")
    # A writer needs a fresh attempt and the release retry guard.
    action = RERUN_FAILED if lost == [NIGHTLY_INSTALL] else RERUN_ALL
    return Decision(action, f"lost: {quoted(lost)}")


def evaluate(run: dict, repo: str, github: GitHub) -> Decision:
    """Fetch what `decide` needs for one run."""
    if out_of_scope(run, repo):
        return decide(run, [], {}, repo, None, None)
    pages = github.get(
        f"repos/{repo}/actions/runs/{run['id']}/attempts/{run['run_attempt']}/jobs",
        paginate=True,
        per_page=100,
    )
    jobs = [job for page in pages for job in page["jobs"]]
    annotations = {
        job["id"]: github.get(
            f"repos/{repo}/check-runs/{job['id']}/annotations", per_page=100
        )
        for job in jobs
        if may_be_unacquired(job)
    }
    head_sha = newest_nightly = None
    if workflow_path(run) == NIGHTLY:
        # A later install-only attempt has no prepare job. Its unique name
        # identifies the read-only job; all writer attempts still need the guard.
        install_only = (
            run["run_attempt"] > 1 and len(jobs) == 1 and jobs[0]["name"] == NIGHTLY_INSTALL
        )
        if not install_only and not any(
            job["name"] == "Guard retries and prepare nightly release" for job in jobs
        ):
            return Decision(SKIP, "the nightly workflow lacks the retry guard")
        head_sha = github.get(f"repos/{repo}/git/ref/heads/main")["object"]["sha"]
        # One page, newest first. A run of any branch moves the nightly tag.
        latest = github.get(
            f"repos/{repo}/actions/workflows/nightly.yml/runs", per_page=30
        )
        newest_nightly = max(item["run_number"] for item in latest["workflow_runs"])
    return decide(run, jobs, annotations, repo, head_sha, newest_nightly)


def recent_runs(repo: str, hours: int, github: GitHub) -> list[dict]:
    since = datetime.now(timezone.utc) - timedelta(hours=hours)
    runs = []
    for path in WORKFLOWS:
        pages = github.get(
            f"repos/{repo}/actions/workflows/{path.rsplit('/', 1)[1]}/runs",
            paginate=True,
            branch="main",
            status="completed",
            created=f">={since:%Y-%m-%dT%H:%M:%SZ}",
            per_page=100,
        )
        for page in pages:
            runs += [
                run
                for run in page["workflow_runs"]
                if run["conclusion"] in ("failure", "cancelled")
            ]
    return runs


def main(argv: list[str], github: GitHub, env: dict[str, str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--dry-run", action="store_true", help="rerun nothing")
    parser.add_argument("--hours", type=int, default=24)
    parser.add_argument("--run-id", type=int, action="append", default=[])
    args = parser.parse_args(argv)
    repo = env["GITHUB_REPOSITORY"]

    failed = False
    lines = []
    runs = []
    try:
        if args.run_id:
            runs = [github.get(f"repos/{repo}/actions/runs/{i}") for i in args.run_id]
        else:
            runs = recent_runs(repo, args.hours, github)
    except GitHubError as error:
        failed = True
        lines.append(f"- run list: error ({' '.join(str(error).split())})")
    for run in runs:
        label = WORKFLOWS.get(workflow_path(run), "uncovered workflow")
        label = f"{label} run {run['id']} attempt {run['run_attempt']}"
        try:
            action, reason = evaluate(run, repo, github)
            if action in ENDPOINTS:
                path = f"repos/{repo}/actions/runs/{run['id']}"
                # The endpoint reruns the newest attempt, which can be one that
                # started by hand after this sweep read the run.
                if github.get(path)["run_attempt"] != run["run_attempt"]:
                    action, reason = SKIP, "a newer attempt exists"
                elif args.dry_run:
                    action = f"would {action}"
                else:
                    github.post(f"{path}/{ENDPOINTS[action]}")
        except GitHubError as error:
            failed = True
            action, reason = "error", " ".join(str(error).split())
        lines.append(f"- {label}: {action} ({reason})")

    report = "\n".join(lines) or "No failed or cancelled run to check."
    print(report)
    if env.get("GITHUB_STEP_SUMMARY"):
        with open(env["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as summary:
            summary.write(report + "\n")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:], GitHub(), dict(os.environ)))
