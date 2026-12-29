---
status: reviewed
last_verified: 2026-12-23
confidence: high
---
# Daemon failure handling

The daemon aborts itself only when its whole async runtime is frozen. Slow or
stuck work never ends the process. The daemon logs two conditions and shows
them in `daemon status`: changed files that wait, and maintenance that blocks
writes.[^adr]

## What the daemon does for each kind of failure

Each daemon failure has one owner and one response:

| Condition | Response | Where |
|---|---|---|
| No async task can run for `watchdog_stall_secs` (default 300 s) | An OS thread writes the trip file and aborts the process | `watchdog.rs` |
| Repeated aborts | A new daemon refuses to start (exit code 75) until a growing delay ends | `watchdog.rs::check_boot_backoff` |
| A supervised task panics | It restarts forever, after 1 s doubling to 60 s | `supervisor.rs` |
| Changed files wait longer than `watchdog_stall_secs` | A warning, plus the count and age in `daemon status` | `status.rs::warn_about_slow_work` |
| Maintenance holds the write lane longer than `watchdog_stall_secs` | A warning, plus the time in `daemon status` | `status.rs::warn_about_slow_work` |
| 50 watcher reindexes in a row change nothing | A warning that names the file | `state.rs::record_watcher_reindex` |
| Old index versions reach the hard limit | Writes wait until maintenance deletes versions | `backpressure.rs`, `debt.rs` |

## Why the watchdog checks one heartbeat and not each task

The daemon watchdog once checked a heartbeat for each supervised task. A task
that waited for a long index, a long prune, or a lock sent none, so the
watchdog killed a daemon that worked. Each long step then needed its own
heartbeat call, and each new step could forget one. One small async task now
sends the only heartbeat. It does no other work, so it stops only when the
runtime can run nothing.[^adr]

A task that is stuck forever does not end the process. The operator sees it in
the log and in `daemon status` only when changed files wait behind it, or when
it is the maintenance pass that blocks writes. Other stuck work, such as a
stalled query, shows nothing.[^status]

## How a restart clears stuck daemon work

`hallouminate daemon restart` clears stuck work, but it can need a second try.
Shutdown waits up to 30 s for requests and maintenance, and the command waits
only 10 s. If the command fails, run it again after the daemon stops.[^stop]

The daemon serves 64 connections at a time. When all of them are busy, it
reads up to 8 more in a reserved lane. There it serves only `Shutdown`,
`Status` and `Ping`, so `restart`, `stop` and `status` still work. It answers
every other request at once with a retryable error. A reserved connection has
1 s to send its request.[^permits]

When shutdown starts with all 64 in use, a connection that has not sent its
request closes at once. A request that already runs still gets the 30 s drain,
so `stop` can time out although the daemon accepted the shutdown.[^permits]

At exit the process waits at most 1 s for blocking work. So a file read that
never returns cannot keep the old process alive.[^exit]

## Why the watcher queue cannot grow without limit

The watcher queue holds file paths, not file contents, and each path once. A
newer change of a file replaces the older one, because the watcher reads the
file only when it indexes it. The queue holds at most 4,096 paths. Above that,
the daemon records the directory instead and scans it at the next reconcile
tick (default 60 s).[^queue]

## Rejected alternatives

These designs for daemon failure handling were tried or examined, and rejected:

- An escalation ladder for crash loops and useless reindexes. Its actions
  changed nothing: one wrote a status field, the other started a maintenance
  pass that the scheduler starts anyway.[^adr]
- An abort when the queue does not drain. A restart loses the work in progress
  and starts the same work again.[^adr]
- `tokio-graceful-shutdown`: it has no restart primitive, and it cannot stop a
  running `spawn_blocking` closure.[^frameworks]
- `ractor-supervisor`: it stops when restarts exceed a limit, but the daemon
  must continue.[^frameworks]

See [[maintenance-compaction-index-deltas]] for maintenance and
[[watcher-batched-reconcile-adr]] for watch installation.

[^adr]: `docs/adr/daemon-rework-007.md`; the abort itself follows `docs/adr/daemon-rework-004.md` and `docs/adr/daemon-rework-005.md`
[^queue]: `crates/hallouminate-daemon/src/watch/mod.rs::PendingPaths`
[^status]: `crates/hallouminate-daemon/src/status.rs::warn_about_slow_work`
[^stop]: `crates/hallouminate-daemon/src/server.rs::SHUTDOWN_DRAIN_TIMEOUT`; `crates/hallouminate-daemon/src/lifecycle.rs::STOP_TIMEOUT`
[^exit]: `crates/hallouminate/src/main.rs::BLOCKING_WORK_EXIT_LIMIT`
[^permits]: `crates/hallouminate-daemon/src/server.rs::MAX_CONCURRENT_CONNECTIONS`; `crates/hallouminate-daemon/src/server.rs::RESERVED_CONNECTIONS`; `crates/hallouminate-daemon/src/server.rs::serve_on_listener`
[^frameworks]: `docs/adr/infrastructure-ownership-001.md`; `docs/adr/infrastructure-ownership-003.md`

_Source: ADR daemon-rework-007 · Updated: 2026-12-29 · Supersedes: supervisor-restart-ladder_
