# Dependabot auto-merge trigger

`.github/workflows/dependabot-automerge.yml` runs on `pull_request`, not `pull_request_target`.

## Why not pull_request_target

From 2026-12-02, GitHub blocks `pull_request_target` on public repositories unless an Actions policy allows it. Every run then ended in `startup_failure` with zero jobs. The cause shows only as an annotation on the run page: "GitHub restricts `pull_request_target` on public repositories by default." `gh run view` says only "a workflow file issue".

Allowing the trigger is a repository setting. The workflow change avoids that setting.

## How pull_request stays safe

- GitHub gives a Dependabot `pull_request` run a read-only `GITHUB_TOKEN`. The job's `permissions` block raises it to `contents: write` and `pull-requests: write`.
- The run loads the workflow file from the event's merge commit (`github.sha`), not from `main`.
- A separate `guard` job runs first with only `contents: read` and no action. It compares the blob SHA of `dependabot-automerge.yml` at `github.sha` with the one at `github.event.pull_request.base.sha` through the contents API. A failed lookup writes no output.
- Only when the blobs match does the `arm` job start. It is the only job with an action (`dependabot/fetch-metadata`) and the write token. Otherwise the `disarm` job, which runs no action, turns auto-merge off.
- The guard must be its own job. A JavaScript action's `pre:` script runs at job start whatever the step's `if:` says, so a guard step in the same job cannot stop a bumped action.
- The guard pins to event SHAs, not `gh pr diff`. The live PR diff can change after the run loaded its workflow.
- The job never checks out or runs PR code.

## Gotcha

Renovate has its own auto-merge (`platformAutomerge` in `renovate.json`). This workflow acts only on PRs that `dependabot[bot]` opened. For other PRs the job is skipped.
