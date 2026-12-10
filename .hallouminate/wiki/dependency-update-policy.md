# Dependency update policy

A new RustSec advisory or a yanked crate must not block every open PR. The required `deny` check runs only `cargo deny check bans`. Advisories run in a separate job that does not block a merge, and in a daily re-check that opens an issue. Renovate owns version updates. Dependabot opens only security updates.

## Why: the December 2026 log-jam

On 2026-12-03, RUSTSEC-2026-0628 (calamine below 0.39) and the yanked pin-project-lite 0.2.17 made the required `deny` check fail on `main` and on every open PR at the same time. About 12 Renovate, Dependabot, and docs PRs went red, and none of them caused it. Auto-merge stopped.

- The fix (calamine 0.39) existed, but Renovate held it as rate-limited. Ten open Renovate PRs filled the default `prConcurrentLimit` of 10, and several of them need a human (Rust nightly, Node 26, a Windows runner).
- RUSTSEC-2026-0628 had no GitHub Advisory Database entry. So no Dependabot alert existed, and Renovate's `vulnerabilityAlerts` did not treat the bump as a security update.
- Neither bot acts on a yanked crate.
- The daily security re-check failed for three days with no visible signal. GitHub sends a scheduled-run failure only to the user who created the workflow.
- Renovate and Dependabot both opened version updates, so some PRs were duplicates (#847 and #884).

PR #889 bumped calamine and pin-project-lite and unblocked the queue. The research is in the local briesearch report `dependency-pr-logjam-advisory-gating` (not in git).

## What the configuration does now

- `.github/workflows/ci.yml`: the job `deny` runs `check bans` and stays a required check under the same name, so the ruleset does not change. The job `advisories (not required)` runs `check advisories`. A red advisories job shows the problem but does not stop auto-merge.
- `.github/workflows/security-recheck.yml`: the scheduled `cargo-deny advisories` job opens an issue with the `security-recheck` label, assigned to the repository owner, or comments on the open one.
- `renovate.json`:
  - `osvVulnerabilityAlerts: true` reads OSV, which includes RustSec. A security PR skips `minimumReleaseAge`, the schedule, and the PR limits. OSV alerts cover direct dependencies only, and the option is experimental.
  - `vulnerabilityAlerts` adds only the `security` label. Do not put `automerge` there. Renovate copies `vulnerabilityAlerts` into a `force` block on each security rule, and `force` overrides every package rule, including the `ort` hold that needs a human (Copilot review on #908). A security PR auto-merges only when the normal patch or minor rules allow it.
  - `lockFileMaintenance` regenerates `Cargo.lock` every Monday and auto-merges. A package rule sets `minimumReleaseAge: null` for it, because lockfile maintenance has no release timestamp and the global 7-day age would keep it pending. This is expected to move transitive yanked crates forward. It is not yet verified on this repo.
  - `prConcurrentLimit: 20`, so PRs that wait for a human do not hold every slot.
  - The Dependabot groups (text-splitter with tokenizers, lancedb with arrow) and the arrow-major ignore are now Renovate `packageRules`.
- `.github/dependabot.yml`: `open-pull-requests-limit: 0` for both ecosystems. This turns off version-update PRs and keeps Dependabot security updates for GitHub Advisory Database alerts.

## When an advisory has no fix

Add a `deny.toml` `[advisories] ignore` entry with a `reason` and an `expiry` date (cargo-deny 0.21.0 or later). The ignore stops working after that date, so the advisory comes back for review.

## Rejected

- A merge queue. It does not stop one repo-wide check from failing every PR, and every required workflow would need a `merge_group` trigger.
- Advisories only on PRs that change `Cargo.lock`. cargo-deny has no diff-scoped advisory mode. The required `review` check (dependency-review) is diff-scoped, but it knows only GitHub Advisory Database entries.

## Related

- [[macos-ci-runs-only-on-main]]: the required checks on `main` and the `build & test` aggregate.
- [[windows-support]]: the Windows CI leg.
