# macOS CI runs only on main

The CI `build & test` matrix runs macOS only on a push to `main`, on the daily schedule, on `workflow_dispatch`, or on a PR with the `ci:macos` label. A PR without the label gets a green required check with no macOS leg. A macOS-only failure therefore shows first on `main`, after the merge. From 2026-11-26 to 2026-11-29, every `main` run failed this way while all PRs were green.

Add the `ci:macos` label to a PR that touches paths, file systems, sockets, temporary directories, or process behavior. Check the `main` run after each merge.

## How the matrix is chosen

- The `setup` job in `.github/workflows/ci.yml` picks the OS list (the `os` output of its `pick` step). The same step picks the Windows job; see [[windows-support]].
- A pull request gets `["ubuntu-latest"]`. A PR with the label `ci:macos`, and every other event, gets `["ubuntu-latest","macos-latest"]`.
- The workflow has no `labeled` trigger since 2026-12-07. Dependabot adds its labels one by one after it opens a PR, and each label started one more full run on the same commit (five runs on PR #892). Adding `ci:macos` takes effect on the next push, or on a close and reopen.
- Why: this keeps PR wall-clock time and macOS runner minutes down.

## Why the required check stays green

- The `main` ruleset requires the checks `build & test`, `deny`, `review`, and `changelog`.
- `build & test` is an aggregate job (`build-test` in `ci.yml`). It fails unless every matrix leg succeeds.
- On an unlabeled PR, the matrix has no macOS leg. The aggregate sees only Ubuntu, so it passes.
- On `main`, the macOS leg exists. The aggregate fails after the merge.

## The 2026-11-26 to 2026-11-29 incident

- The last green `main` run was `6ec86a1` on 2026-11-26 at 06:01 UTC.
- The first red `main` run was `b370b9d`, `fix(watch): retire registrations for deleted roots (#786)`, on 2026-11-26 at 07:00 UTC.
- Each `main` run through `f616b59` (2026-11-29 at 03:47 UTC) failed. In that last run, only `build & test (macos-latest)` and the aggregate failed.
- The run for `f133bb4` was still in progress when this page was written.

## macOS portability rules for tests

- Use the canonical tempdir helpers. On macOS, `/var` is a symlink to `/private/var`, so a tempdir path and its canonical form differ. See the helpers at `crates/hallouminate-config/src/lib.rs:2593` and `crates/hallouminate/src/cli/config.rs:656`.
- APFS rejects file names that are not valid UTF-8. A test that needs such a name must be `#[cfg(not(target_os = "macos"))]`, as at `crates/hallouminate-daemon/src/server.rs:1375-1377`.

## Reading a macOS failure

The test step runs `cargo nextest run --workspace --locked` with no `--no-fail-fast` (`build-test-matrix` in `ci.yml`), and the repository has no nextest config file. <speculative> So one red run can show only some of the macOS failures. Run the macOS leg again after each fix, or run the failing tests locally with `--no-fail-fast`.

A macOS job that never got a runner is not a test failure. `.github/workflows/rerun-unacquired.yml` reruns such a run on `main` by itself. See [[release-ceremony]].

## Related

- [[worktree-dev-gotchas]] — other environment traps for agents in this repository.
- [[tracing-callsite-interest-test-gotcha]] — a test that fails under parallel threads but passes under nextest.

_Source: `.github/workflows/ci.yml`; `gh run list` for `main`, 2026-11-29 · Updated: 2026-12-29 · Supersedes: —_
