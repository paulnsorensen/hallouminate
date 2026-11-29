# Two operation rows per call, joined by a request identifier

<certain> One call to the Hallouminate daemon writes two rows to the operations log: a `daemon_op` row from the daemon and a `client_call` row from the MCP server or the CLI. Both rows share one `request_id`. **Implemented on 2026-11-29 by PR #755** (merge `f133bb4`). From 2026-11-15 to 2026-11-29 this ADR was accepted and not implemented. See [[operations-log-implementation]] for how the rows are written.

## ADR-002: Write a daemon row and a client row for each call  [status: accepted; implemented 2026-11-29 (#755)]

- **Context:** <certain> The daemon can time its own stages, but it cannot see the MCP handler time, the response serialization, or a call that never reaches it. A client that gives up leaves no trace of how the daemon ended the operation. The write-path and rerank designs need to know which side of the socket is slow.
- **Decision:** <certain> The client generates the `request_id` (32 lowercase hex characters) and sends it in an optional `DaemonRequest.request_id` field; the daemon generates one when the field is absent. The daemon row carries `op`, `outcome`, `duration_ms`, and the stage durations, which are `tracing` spans under one root span. The write wait of `add_markdown` is three stages, `debt_gate_wait`, `corpus_lock_wait`, and `write_lane_wait`, one for each sequential wait of `backpressure::acquire`.[^3] The client row carries `client`, `tool`, the handler time, `daemon_round_trip_ms`, and `response_bytes`, which is the byte length of the daemon response that the client received. Version 1 has no serialization time field, because the MCP library encodes the response after the handler returns; the handler time minus `daemon_round_trip_ms` gives the client-side time. The daemon sees a client disconnect only when it writes the response, and the operation runs to completion; the daemon row keeps the outcome of the operation, and version 1 has no `client_gone` reason.[^4] The outcome values are `ok`, `invalid_params`, `internal`, `retryable`, `cancelled`, and `unavailable`. `unavailable` appears only on a client row. `cancelled` carries `reason`: `shutdown` on a daemon row and `timeout` on a client row. A call that the client rejects before the send writes one client row. A request that the daemon rejects before dispatch (an unauthorized peer, a line that does not parse, or a line over the size cap) still writes one daemon row with `outcome` `invalid_params`; `op` is `unknown` when the line did not parse. `daemon status`, `daemon stop`, and `daemon restart` write client rows, and the internal bootstrap probe writes no client row. A field with no measured value is null.
- **Alternatives:** <certain> One daemon row with client timings sent on the next request loses the last call of a session and every call that cannot reach the daemon. A daemon row alone cannot locate time outside the daemon.
- **Consequences:** <certain> The row count doubles, and a reader joins on `request_id`. `DaemonRequest` has no `deny_unknown_fields`, so the optional field is additive.[^1] A daemon that is older than the client writes no row, so the reader sees a client row alone. The client must classify its own timeout as `cancelled` before `call_raw_with_timeout` turns it into the retryable error that the caller receives.[^2]

## As built (2026-11-29)

- The bootstrap probe writes no client row, but the daemon still writes a `ping` daemon row for it. The daemon writes a row for every request that reaches `handle_connection` (`crates/hallouminate-daemon/src/server.rs:720-736`), and `Ping` maps to `ping` (`crates/hallouminate-daemon/src/ipc.rs:76`). The probe sends `Ping` with no `ClientCall` (`crates/hallouminate-daemon/src/bootstrap.rs:235`).
- The daemon records the outcome before it writes the response (`server.rs:770-777`, then `server.rs:778-782`). Issue #841 tracks the deferred client-gone case.

See [[operation-outcome-record-001]] for the log itself and [[operation-outcome-record-003]] for the identifier in tool responses.

[^1]: `crates/hallouminate-daemon/src/ipc.rs:13-14` (no `deny_unknown_fields`) and `ipc.rs:42-50` (`DaemonRequest.request_id` with `#[serde(default, skip_serializing_if = "Option::is_none")]`).
[^2]: `crates/hallouminate-daemon/src/client.rs::call_raw_with_timeout`; the timeout maps to `cancelled` with reason `timeout` at `client.rs:366-378`.
[^3]: `crates/hallouminate-daemon/src/backpressure.rs:35-53`; the three stages are at `backpressure.rs:39-51`.
[^4]: `crates/hallouminate-daemon/src/server.rs:770-782`.

_Source: mold session for issues #454 and #456; PR #755 · Updated: 2026-11-29 · Supersedes: —_
