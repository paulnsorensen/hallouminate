# Tracing callsite interest test gotcha

A test that captures `tracing` events with a scoped subscriber can miss an event when another test runs on a parallel thread. The cause is the callsite interest cache in `tracing-core` 0.1.36 (`Cargo.lock:7479-7480`). With exactly one live dispatcher, a new callsite takes its interest only from the default dispatcher of the thread that registers it. A parallel test with no subscriber can therefore cache `Interest::never` for the callsite, and the capture never sees the event.

Status on 2026-11-29: **fixed on `main`**. PR #838 merged as `88cedcc`.

## The failing test

- `file_not_in_pool_only_drops_log_at_debug_and_still_warns_the_caller` (`crates/hallouminate-domain/src/search.rs:1999`).
- It runs `search_fused` with `.with_subscriber(capture.clone())`, where `capture` is a `SearchTraceCapture` (`search.rs:1933`, `search.rs:2007-2011`).
- It asserts one `ripgrep signal resolved` DEBUG event. It fails at `search.rs:2029` with 0 events.

## The mechanism

1. The `SearchTraceCapture` dispatcher is the only live dispatcher in the `hallouminate-domain` test binary. So `tracing-core` sets `has_just_one`.
2. In that mode, a callsite that registers for the first time asks only the registering thread's default dispatcher for its interest.
3. A parallel test calls `search_fused` with no subscriber. Its thread registers the same `debug!` callsite first. That thread has no default dispatcher, so the callsite caches `Interest::never`.
4. The capture test then runs the callsite, and the cached interest skips the event.

The PR #838 description states this mechanism from the `tracing-core` source (`callsite.rs`, `register_dispatch`). This page did not read that source again.

## Evidence from PR #838

Command: `just verify cargo test -p hallouminate-domain --lib search::tests` in a loop.

| Tree | `--test-threads=32` | default threads | `--test-threads=1` |
| --- | --- | --- | --- |
| `main` (`a8b5998`) | 47 of 200 runs fail | 42 of 200 runs fail | 0 of 100 runs fail |
| PR #838 branch | 0 of 200 runs fail | 0 of 200 runs fail | not measured |

All failures are this test at `search.rs:2029`. The single-thread result agrees with a cross-thread cause.

## Why CI stays green

CI runs the suite with `cargo nextest run` (`.github/workflows/ci.yml:200`). Nextest runs each test in its own process, so no parallel thread registers the callsite first. The failure shows in a plain `cargo test` run with more than one thread, such as the PR #838 loop.

## The fix in PR #838

- Test code only. `SearchTraceCapture::new` replaces `Default`.
- `new` keeps one idle `NoSubscriber` dispatcher registered for the process. With two live dispatchers, `tracing-core` computes interest from every live dispatcher, so the cached interest includes the capture.
- Remaining risk, per the PR: a registration that starts before the first `SearchTraceCapture::new` and ends after it can still store a stale interest.

## Rules that follow

- A failure of this test with 0 captured events is this gotcha, not a regression in `search_fused`. Run it again with `--test-threads=1` to confirm.
- A new test that captures events with a scoped subscriber has the same risk when its binary has one live dispatcher. Keep a second idle dispatcher live, as PR #838 does.
- PR #838 merged on 2026-11-29 (`88cedcc`). The remaining risk in the section above still applies.

## Related

- [[macos-ci-runs-only-on-main]] — another case where the CI result differs from a local run.
- [[worktree-dev-gotchas]] — other test and environment traps.

_Source: PR #838 description (merged as `88cedcc`); `crates/hallouminate-domain/src/search.rs` at `f133bb4` · Updated: 2026-11-29 · Supersedes: —_
