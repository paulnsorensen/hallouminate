---
status: reviewed
last_verified: 2026-12-23
confidence: high
---
# Daemon failure handling

The daemon aborts itself only when its whole async runtime is frozen. Slow or
stuck work never ends the process. The daemon logs that work and shows it in
`daemon status`.[^adr]

## What the daemon does for each kind of failure

Each daemon failure has one owner and one response:

| Condition | Response | Where |
|---|---|---|
| No async task can run for `watchdog_stall_secs` (default 300 s) | An OS thread writes the trip file and aborts the process | `watchdog.rs` |
| Repeated aborts | The next boot waits, with a growing delay | `watchdog.rs::check_boot_backoff` |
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

A task that is stuck forever does not end the process. The operator sees it
in the log and in `daemon status`, and `hallouminate daemon restart` clears it.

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
[^frameworks]: `docs/adr/infrastructure-ownership-001.md`; `docs/adr/infrastructure-ownership-003.md`

_Source: ADR daemon-rework-007 · Updated: 2026-12-23 · Supersedes: supervisor-restart-ladder_
