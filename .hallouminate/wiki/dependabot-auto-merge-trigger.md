# Dependabot auto-merge trigger

`.github/workflows/dependabot-automerge.yml` runs on `pull_request`, not `pull_request_target`.

## Why not pull_request_target

From 2026-12-02, GitHub blocks `pull_request_target` on public repositories unless an Actions policy allows it. Every run then ended in `startup_failure` with zero jobs. The cause shows only as an annotation on the run page: "GitHub restricts `pull_request_target` on public repositories by default." `gh run view` says only "a workflow file issue".

Allowing the trigger is a repository setting. The workflow change avoids that setting.

## How pull_request stays safe

- GitHub gives a Dependabot `pull_request` run a read-only `GITHUB_TOKEN`. The job's `permissions` block raises it to `contents: write` and `pull-requests: write`.
- The run uses the workflow file from the PR head. Dependabot changes only version refs, so the step bodies stay as written on `main`.
- A guard step runs first. When the PR changes `dependabot-automerge.yml`, the job skips `dependabot/fetch-metadata` and the policy, and the disable step turns auto-merge off. A Dependabot bump of `fetch-metadata` thus never runs the new action with the write token before a human reviews it.
- The job never checks out or runs PR code.

## Gotcha

Renovate has its own auto-merge (`platformAutomerge` in `renovate.json`). This workflow acts only on PRs that `dependabot[bot]` opened. For other PRs the job is skipped.
