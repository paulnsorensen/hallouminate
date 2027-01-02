# Operations log implementation

The operations log shipped in PR #755 (merge `f133bb4`, 2026-11-29). It implements [[operation-outcome-record-001]], [[operation-outcome-record-002]], and [[operation-outcome-record-003]]. The daemon queues its rows and a writer thread appends them. A client appends its row synchronously. At process exit, the log guard flushes the queued rows first, with a bounded wait of 5 s.

This page records how the log works and why. The user reference is `site/src/content/docs/operations-log.md`.

## Where the rows go

- Each row goes to a daily segment, `operations-YYYY-MM-DD.jsonl` by UTC date, in the state directory.
- The state directory is `xdg::state_dir()`: `$XDG_STATE_HOME` or `~/.local/state`, joined with the build channel's app directory (`crates/hallouminate-config/src/xdg.rs:19`). A dev build therefore writes to `hallouminate-dev`. See [[build-channel-paths]].
- `OpLog::from_config` resolves that directory (`crates/hallouminate-daemon/src/oplog/writer.rs:117`).


- On Unix, `append` creates the log directory with mode 0700, including missing parents (`create_private_dir_all` in `writer.rs`, PR #865). The log lock files are 0600 (`open_lock_file` in `crates/hallouminate/src/logging.rs`).

## Daemon rows: a queue and a writer thread

The daemon writes one `daemon_op` row per request from a `tracing` layer, not from inline calls.

- `logging::install` adds the row layer only for the daemon role with `[logging] operations` on (`crates/hallouminate/src/logging.rs:129-160`). Every role creates an `OpLog`, so a client can still append its own row.
- The layer sends each finished row into a bounded `RowQueue` of 1024 rows (`crates/hallouminate-daemon/src/oplog/row_layer.rs:33`).
- One thread, `oplog-writer`, drains the queue and calls `append_and_enforce_cap` (`row_layer.rs:113-171`).
- When the queue is full, `try_send` drops the row and warns once. When the thread does not spawn, the layer drops rows. A request never waits for disk.
- Drop of the queue joins the writer thread (`row_layer.rs:189-196`).

Why a queue: a row write must never change the result or the latency of an operation (ADR-001). A lost row under load is the accepted cost.



### Stage span names have one owner

- `hallouminate_domain::oplog` owns `TARGET`, `STAGE_SPAN`, and `stage()` (PR #868). The domain ground pipeline calls `crate::oplog::stage`, and `row_layer.rs` re-exports the same items, so `hallouminate_daemon::oplog::stage` keeps its path.
- Why: the domain crate cannot depend on the daemon crate. Before #868 it copied the two strings, and only the end-to-end test `crates/hallouminate/tests/it/oplog_stages.rs` caught drift.
- `crates/hallouminate-daemon/tests/oplog_docs.rs` checks that each stage name in the docs table appears as a `stage("<name>")` call or a `_STAGE` constant in the code (PR #866).

## Client rows: a synchronous append

- `ClientCall::write` calls `self.log.append(&record)` on the calling thread (`crates/hallouminate-daemon/src/oplog/client_call.rs:169`).
- A client call that drops while open writes a `cancelled` row without the answer fields (`client_call.rs:173-194`). The reason is `shutdown`, unless the call already holds a cancelled outcome.
- `append` never deletes a segment (`writer.rs:181-183`). Only the daemon enforces the size cap.

## Flush at exit

`LogGuard` drop runs three steps in this order (`crates/hallouminate/src/logging.rs:83-108`):

1. `oplog.flush()` waits for the queued rows. The wait has a limit of `FLUSH_TIMEOUT`, 5 s (`writer.rs:20`, `writer.rs:165-176`).
2. Drop of the tracing `WorkerGuard` flushes the text log, with its own bounded wait.
3. The guard sets the slot to closed, which releases the log lock.

Why rows first: the rows are the contract. The text log is lossy by design.

## The size cap

- `append_and_enforce_cap` runs only in the daemon (`writer.rs:191-193`).
- `enforce_cap` deletes the oldest segments until all segments fit in `operations_max_total_bytes` (`writer.rs:311-349`, `writer.rs:388-440`).
- It never deletes the segment of the current UTC date.
- After a failed cap check, the next check waits `CAP_RETRY_DELAY`, 30 s (`writer.rs:18`).

## Torn rows and write failures

- `write_line` takes a lock, repairs the segment tail, then writes (`writer.rs:300`).
- `recover_unterminated_row` keeps an unterminated tail only when it parses as an `OperationRecord`. Otherwise it truncates the tail (`writer.rs:443-464`). A crash mid-write therefore costs at most one row.
- A write failure is latched. The first failure logs WARN, and the next ones log DEBUG (`writer.rs:277-286`). A full disk does not flood the text log.

## Which calls write rows

- The daemon writes a `daemon_op` row for every request that reaches `handle_connection`. The root span takes `req.payload.op_name()` (`crates/hallouminate-daemon/src/server.rs:720-736`).
- This includes `ping`. `ipc.rs:76` maps `Ping` to `"ping"`.
- The bootstrap probe `running_daemon_verdict` sends `Ping` through `call_raw_quiet` with no `ClientCall` (`crates/hallouminate-daemon/src/bootstrap.rs:235`). So the probe writes a daemon `ping` row and no client row.
- The daemon records the outcome before it writes the response (`server.rs:770-777` before `server.rs:778-782`). A client that is gone does not change the row. Issue #841 tracks this deferred item.

## Reading the log

- DuckDB reads the segments with the glob `operations-*.jsonl`.
- `transport_ms` is not a stored field. The reference derives it as `daemon_round_trip_ms - daemon_ms` (`site/src/content/docs/operations-log.md:245`, `:271`).
- Every MCP tool response carries the `request_id` for the join (`crates/hallouminate/src/mcp/tools.rs::finish_call`).

## Related

- [[daemon-failure-logging]] — the one failure event per request, which the text log carries.
- [[per-process-log-files]] — the text log files that share the state directory.

_Source: PR #755 (merge `f133bb4`); PR #865; PR #866; PR #868 · Updated: 2027-01-02 · Supersedes: —_
