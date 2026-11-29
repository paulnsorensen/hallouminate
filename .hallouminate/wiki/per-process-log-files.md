# Per-process log files

Since PR #788 (merge `f616b59`, 2026-11-29), each hallouminate process writes its own text log file in the state directory. The daemon writes `daemon.log`. An MCP server writes `serve-<pid>.log`. A CLI command writes `cli-<pid>.log`. One shared byte budget bounds all files, and retention never deletes a file of another live process.

Before #788, all processes wrote one shared `hallouminate.log`. That file is now legacy. Retention counts it and removes it only when it is settled. All facts below are in `crates/hallouminate/src/logging.rs` unless the citation names another file. The module doc at `logging.rs:1-36` is the full contract.

## File names and roles

- `LogRole` has three values: `Daemon`, `Serve`, and `Cli` (`logging.rs:71-81`).
- The state directory is per build channel. See [[build-channel-paths]].
- A file appears on the first record. A command that logs nothing leaves no file.
- When another process holds the lock on `daemon.log`, the daemon writes `daemon-<pid>.log`. It moves back to `daemon.log` at a later rotation.
- New files are owner-only on Unix.
- `daemon-bootstrap.log` is not in these families. `bootstrap.rs:83` writes it with its own cap (`crates/hallouminate-daemon/src/bootstrap.rs:33`, `:183`). The test at `logging.rs:1376` keeps it out of the families.

## Rotation

- A file rotates at `max_file_bytes`.
- Archives are `<name>.log.1`, `.2`, and so on. The highest number is the newest.
- A single record larger than the file limit is dropped.
- The writer is a lossy non-blocking writer (`logging.rs:188-220`). A full buffer drops records. It never blocks the process.

## Retention

- `max_total_bytes` bounds all files together, including the legacy `hallouminate.log`.
- Retention runs at startup and after each rotation (`log_writer` calls `reap_legacy_dated_logs`, then `prune`, at `logging.rs:188-220`).
- `prune` takes the `.log-retention` lock. Its budget is `max_total_bytes` minus `max_file_bytes`, so the active file always has space (`logging.rs:560-600`).
- `remove_excess` removes oversized removable archives first, then other removable files, oldest first (`logging.rs:602-652`).
- When more than 32 dead pid families exist, the startup pass removes the oldest families (`MAX_DEAD_FAMILIES`, `logging.rs:669-709`).
- `prune` claims every lock file. A successful claim proves that the owner is dead, and the claim drop unlinks the orphan lock file (`logging.rs:711-717`).
- `reap_legacy_dated_log` removes the old dated files `hallouminate.YYYY-MM-DD.log` (`logging.rs:1088-1111`).

## What retention may remove

`is_removable` decides (`logging.rs:763-785`):

- The writer's own archives are removable. Its own active file is not.
- The files of a dead owner are removable.
- A legacy file is removable only when it is settled.

How a dead owner is proved: each `<name>.log` has an advisory lock file, `<name>.log.lock`. A free lock proves that the owner is dead, also when the operating system reuses the pid. A pid check alone cannot prove this.

## Why the legacy file needs a grace period

An old binary can still write `hallouminate.log`. That writer takes no lock and keeps its archive names in memory. If retention removes one of its archives, the next rotation of the old writer panics (`logging.rs:730-761`). So a legacy file counts as settled only after 24 h with no writes (`LEGACY_ACTIVE_GRACE`). Legacy archives rank by descending index (`logging.rs:722-728`).

## Waits and limits

The constants are at `logging.rs:55-69`:

| Constant | Value | Why |
| --- | --- | --- |
| `LOCK_WAIT` | 500 ms | It is shorter than the 1 s `WorkerGuard` flush wait. |
| `RETENTION_WAIT` | 1 s | The wait for the `.log-retention` lock. A stuck holder makes the caller skip its pass (`logging.rs:529-538`). |
| `OPEN_RETRY_DELAY` | 5 s | After a failed open or write, records go to stderr for this time. Then the writer opens the file again (`logging.rs:885-923`). |
| `LEGACY_ACTIVE_GRACE` | 24 h | See the previous section. |
| `MAX_DEAD_FAMILIES` | 32 | The limit on dead pid families. |

`retry_until` treats its budget as a deadline, not as an attempt count (`logging.rs:510-521`).

## Panic hook and filter

- `install_panic_hook` emits one ERROR on target `hallouminate::panic` with the thread, the location, the payload, and the backtrace. Then it calls the previous hook (`logging.rs:162-186`).
- A filter with no `hallouminate` directive removes this event.
- The backtrace is empty unless `RUST_BACKTRACE` is set.
- The filter comes from `HALLOUMINATE_LOG`, then `RUST_LOG`, then the default `hallouminate=info`.

## Related

- [[operations-log-implementation]] — the structured rows in the same directory, flushed before the text log at exit.
- [[daemon-failure-logging]] — what the daemon and the client write to these files when a request fails.

_Source: PR #788 (merge `f616b59`) · Updated: 2026-11-29 · Supersedes: the shared `hallouminate.log` (before 2026-11-29)_
