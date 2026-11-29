# Daemon failure logging

Since PR #789 (merge `e8975a6`, 2026-11-29), the daemon writes exactly one text-log event for each error response that it sends. The level follows the error kind. Only an `internal` error includes the message, because other messages can contain request values. The client also writes one WARN event for a failed daemon call, unless the call is quiet or the error is `invalid_params`.

This page is about the text log in [[per-process-log-files]]. The structured outcome of each call is in the operations log. See [[operations-log-implementation]].

## One daemon event per error response

- `handle_connection` calls `log_error_response(op, &response)` once, after it builds the response frame (`crates/hallouminate-daemon/src/server.rs:768-769`).
- For a batch `add_markdown`, `handle_add_markdown_batch` logs each failed item with `log_item_error_response` and the item index and path (`crates/hallouminate-daemon/src/dispatch.rs:1157-1159`).
- The target is `hallouminate::daemon`. The fields are `op`, `item_index`, `item_path`, and `kind` (`crates/hallouminate-daemon/src/failure_log.rs:13-61`).

| Error kind | Level | Message in the event |
| --- | --- | --- |
| `internal` | ERROR | `request failed: <escaped message>` |
| `retryable` | INFO | `request failed`, with no message |
| `invalid_params` | DEBUG | `request failed`, with no message |

At the default filter `hallouminate=info`, the log shows `internal` and `retryable` failures. An `invalid_params` failure shows only at DEBUG.

Why no message below ERROR: the code states that INFO and DEBUG messages can contain request values (`failure_log.rs:10-12`). <speculative> The ERROR level keeps the message because an `internal` message is needed to diagnose a daemon defect.

## Control characters are escaped

`escape_controls` escapes control characters with `escape_debug`. It also escapes the bidirectional marks and the line and paragraph separators (U+200E, U+200F, U+202A to U+202E, U+2028, U+2029, U+2066 to U+2069) as `\u{..}` (`failure_log.rs:63-93`).

Why: a path or a message can contain these characters. Without escapes, one log line can look like two lines, or can show text in a false order.

## `ground` errors do not echo the query

`ground_failure_response` builds the `internal` message for a failed `ground` (`dispatch.rs:909-928`):

- For an `embed`, `config`, `indexer`, or `search` error, the message is only `ground failed (<class> error)`. These errors can contain the query text.
- For an `io`, `db`, or `store schema` error, the message also includes the cause.

So an ERROR event for `ground` never carries the query. Tests:

- `logging_ground_search_failure_has_one_error_and_keeps_wire_message` (`server.rs:1379`) asserts one ERROR event and no query text in the log. It does not run on macOS, because APFS rejects its non-UTF-8 fixture name.
- The assertions at `dispatch.rs:4916-4930` check each class message and that no daemon event carries the private cause.

## Client events

- `call_raw` and the other plain variants use `FailureLog::Warn` (`crates/hallouminate-daemon/src/client.rs:143-147`).
- `log_call_failure` writes one WARN on target `hallouminate::client` with `op`, the escaped socket path, and the escaped error (`client.rs:232-242`, `client.rs:470`).
- It writes nothing for `FailureLog::Quiet`.
- It writes nothing for an `invalid_params` error. A local rejection is the caller's mistake, not a daemon failure.
- The quiet variants are `call_raw_quiet` and `call_raw_with_timeout_quiet` (`client.rs:151-158`, `client.rs:272-282`). Lifecycle commands use them, because an unreachable daemon is a normal answer there.
- A quiet call that fails to decode a response logs DEBUG with `op` (`client.rs:485-504`). A quiet transport failure logs nothing in `client.rs`. The bootstrap callers log their own DEBUG events (`crates/hallouminate-daemon/src/bootstrap.rs:227-261`).

## Client error kinds

- A request that does not encode is `internal`, not `unavailable` (`client.rs:187`). Test: `request_encode_failure_is_internal_not_unavailable` (`client.rs:1349`).
- A daemon that does not answer in time gives a `retryable` error to the caller. The client records that call as `cancelled` with reason `timeout` (`client.rs:366-378`).
- Test for the quiet contract: `quiet_calls_log_no_warning_on_transport_failure` (`client.rs:732`).

## Related

- [[daemon-and-cli]] — the socket protocol and the client.
- [[operation-outcome-record-002]] — the outcome values that the rows carry.

_Source: PR #789 (merge `e8975a6`) · Updated: 2026-11-29 · Supersedes: —_
