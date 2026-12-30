# Daemon and CLI

## Why there's a daemon

LanceDB does not support concurrent writer processes against the same
table. If both a CLI `index` and an MCP `add_markdown` opened LanceDB
directly they would race on table mutations. The daemon is the single
owner of the LanceDB ground directory, per-corpus mutation locks, and
the repository registry. Every other caller — CLI subcommand, MCP
tool, future agent — dials the daemon over a Unix domain socket.



The daemon keeps client-triggered startup and idle exit. It installs no OS service.[^service-policy]
An OS manager restarts a process, not an individual Tokio task. It does not replace task recovery, socket ownership, or cleanup order.
`service-manager` also leaves application policy in place. Its generic API differs from backend-specific capabilities, including systemd restart limits and raw launchd crash policy.
The rejection covers the current lifecycle. A future persistent-service requirement needs a new decision.
The spike does not run live launchd or systemd service tests.[^service-policy]

[^service-policy]: `docs/adr/infrastructure-ownership-002.md:5-17`.

## Socket location

Resolved in this order (`crates/hallouminate-daemon/src/socket.rs`):

1. `HALLOUMINATE_SOCKET` env var — per-process exact override. An empty
   value falls back to the default.
2. `<account-home>/.cache/<app-dir>/daemon.sock` — the default.
   `<app-dir>` is `hallouminate` on a release build (stable, nightly,
   crates.io) and `hallouminate-dev` on a dev build. The account home
   comes from the OS user record; `HOME`, `XDG_RUNTIME_DIR`, and
   `XDG_CACHE_HOME` do not change it. See [[build-channel-paths]].

`--socket PATH` on `index`, `ground`, etc. overrides per-invocation.

The daemon takes a flock on `<socket>.lock` to enforce single-instance
ownership. A second `hallouminate daemon` against the same socket loses
the lock race. It logs at info level ("another hallouminate daemon holds
the single-instance lock; exiting") and exits 0. Only `EWOULDBLOCK` from
the lock counts as a lost race; any other open or lock failure is still
an error and a non-zero exit.[^3]

Why exit 0: the caller polls the socket, so losing the start race is not
a failure. The loser exits before it opens daemon state. Before #790,
each loser logged an error, and one account collected 436 errors in
`daemon-bootstrap.log`. Only the daemon entry point changed. The
library entry point `serve_with_idle_timeout` still returns the error
"another hallouminate daemon already holds …" on a held lock.[^3]

**One socket per account and build channel (#218, #318, #323, #790).**
Single-instance ownership is per socket path, and the default path no
longer depends on the environment. `serve` bootstrap, ordinary clients,
`daemon status`, and `daemon stop` all dial that one path. A daemon that
listens only at the old `$XDG_RUNTIME_DIR/hallouminate/daemon.sock` path
is not adopted. A dev build dials its own `hallouminate-dev` socket, so it
never adopts, stops, or restarts the installed release daemon
([[daemon-canonical-identity-004]]). An explicit `HALLOUMINATE_SOCKET` or
per-command socket path is honored exactly.[^1]

**Cold start (#220).** When the socket is unreachable, bootstrap
spawns a daemon candidate and polls the socket for one 90-second
total budget, using exponential backoff capped at one second. A flock
loser exits before opening daemon state, so concurrent candidates do not
load duplicate models.[^2]

[^1]: `crates/hallouminate-daemon/src/socket.rs:26-57,112-117`; `crates/hallouminate-daemon/src/client.rs:30-84`; `crates/hallouminate-daemon/src/bootstrap.rs:43-115`; `crates/hallouminate-daemon/src/lifecycle.rs:38-107`
[^2]: `crates/hallouminate-daemon/src/bootstrap.rs:24-26,94-153`; `crates/hallouminate-daemon/src/server.rs:119-128`
[^3]: `serve_with_config` (`crates/hallouminate-daemon/src/server.rs:119-128`), the `run_daemon` doc (`server.rs:56-59`), `acquire_single_instance` (`server.rs:818-848`), `serve_with_idle_timeout` (`server.rs:505-508`); PR #790.

## Daemon respawn after an upgrade replaces the binary

A long-lived `hallouminate serve` process can outlive its own binary. An npm
upgrade deletes the binary of each running process. `current_exe()` then
names `<path> (deleted)`, and a daemon respawn from that path failed with
only `No such file or directory (os error 2)`.[^respawn]

`respawn_executable` in `crates/hallouminate-daemon/src/bootstrap.rs` now
resolves the binary in this order:

1. The current path, when it still exists.
2. The path without the ` (deleted)` suffix, when a new binary is there.
3. The live npm package. npm moves the old package to a `.<name>-<suffix>`
   directory, and the resolver maps that directory to `<name>`. It accepts
   only package directories in `node_modules` or `node_modules/@scope`.
4. The image of the running process. This starts the old version, so the
   daemon logs a warning to restart the MCP server.

When the spawn still fails, `connect_or_spawn` in
`crates/hallouminate-daemon/src/client.rs` returns a retryable error that
names the socket and the cause.[^respawn]

[^respawn]: crates/hallouminate-daemon/src/bootstrap.rs::respawn_executable; crates/hallouminate-daemon/src/client.rs::connect_or_spawn; PR #880

## Wire protocol

JSON-lines over the socket: one request line in, one response line
out, the connection closes. There's no in-band correlation id because
the request/response pair maps 1:1 to the connection.

Request envelope:

```json
{
  "cwd": "/path/to/client/cwd",
  "payload": {"op": "ground", "query": "…"}
}
```

Response envelope (success):

```json
{"status":"ok","result":{...}}
```

Response envelope (error):

```json
{"status":"err","kind":"invalid_params","message":"..."}
```

`cwd` is the client's working directory at request time. The daemon
walks it on every request to discover the active repo-layer config
(`.hallouminate/config.toml`) and merges it with the boot baseline.
That's how a single daemon can serve many repos with different configs.

## Reply-size guard

Every daemon reply passes one reply-size guard before it goes on the socket.
`response_frame` in `crates/hallouminate-daemon/src/server.rs` serializes the
reply and its newline. It then compares the length to `MAX_IPC_LINE_BYTES`
(4 MiB, `framing.rs`).[^reply-size]

- A reply that fits goes out unchanged.
- A reply that does not fit becomes an `invalid_params` error. The message
  names the reply size and the limit, for example `response is N bytes; the
  IPC limit is 4194304 bytes`. It tells the caller to narrow the request with
  a smaller `limit` or `corpus`.[^reply-size]

The guard covers every operation: `ground`, `read_markdown`, `list_files`,
`list_tree`, and the others. It replaced a `ground`-only `ground_reply`
check and that check's headroom constant.[^reply-size]

Why: the client reads replies through the same 4 MiB line codec. Before the
guard, an oversized `read_markdown` or `list_files` reply failed on the client
as `max line length exceeded`, with no size and no reason. Now the daemon
sends a small error that the client can read. The request side has a
matching check: `DaemonClient::call_raw` refuses a markdown write batch over
the frame limit before it connects.[^reply-size]

[^reply-size]: `crates/hallouminate-daemon/src/server.rs::response_frame` and its tests; `crates/hallouminate-daemon/src/framing.rs::MAX_IPC_LINE_BYTES`; `crates/hallouminate-daemon/src/client.rs::DaemonClient::call_raw`; PR #586.

_Source: PR #586 · Updated: 2026-10-16 · Supersedes: the `ground`-only `ground_reply` size check_

## Wire compatibility

v1 ships from a single binary — CLI, MCP, and daemon are all the same
executable. There is no protocol-version envelope and no
`#[serde(deny_unknown_fields)]`. Cross-version IPC (a client from one
release talking to a daemon from another) is not a supported
configuration. A future standalone client (third-party Python client,
out-of-process agent) must first add an explicit `version: u32` and a
negotiation handshake.

## CLI subcommands

| Command | Purpose |
|---|---|
| `hallouminate index [--corpus NAME]` | bulk index one or all corpora |
| `hallouminate ground "<query>" [...]` | semantic search; `--format outline\|json\|json-pretty`, `--full`, `--top-files N`, `--chunks-per-file N`, `--limit N`, `--snippet-chars N` |
| `hallouminate serve` | stdio MCP server (auto-spawns daemon if down) |
| `hallouminate daemon [--config PATH]` | run the daemon in the foreground; `daemon status` renders per-task `restarts=N`, the number of changed files that wait, and how long maintenance blocks writes — see [daemon-failure-handling](daemon-failure-handling.md) — one `watcher: N registration(s) degraded` line when `StatusReport.degraded_watch_roots > 0`, which means native watching failed for a folder that exists and those roots reindex on the periodic reconcile tick only, and a list of configured folders that do not exist (`ExtendedStatusReport.missing_folders`, at most 10 by path). Status uses the watcher's last observation, not a fresh filesystem probe. A missing folder is optional: only a `ground` pinned to its corpus warns about it. The watcher schedules a cleanup walk on disappearance and watches and indexes the folder when it appears. Continued absence alone does not schedule more walks, but periodic safety scans still run (`watch.full_scan_interval_secs`, every tick if it equals `watch.reconcile_interval_secs`) |
| `hallouminate config init\|show\|validate\|download` | config inspection / scaffolding |
| `hallouminate hook install\|uninstall [--repo PATH]` | per-repo discovery hook install |
| `hallouminate --version` | prints `hallouminate X.Y.Z (<build label>)`, for example `(stable)`, `(nightly)`, `(crates-io)`, or `(dev)`; see [[build-channel-paths]] |

## Write-lane and per-corpus locks

Mutating ops (`Index`, `AddMarkdown`, `DeleteMarkdown`) take the
per-corpus mutation lock and then a global write-lane semaphore in
that order. Read ops (`Ping`, `ListCorpora`, `ListFiles`,
`ReadMarkdown`, `Ground`) skip both and run concurrently. The lock
order is invariant — taking write-lane first then per-corpus would be
the classic deadlock recipe.

The daemon limits active connections and shares resources across requests:

- The listener takes one of 64 permits before it starts a connection
  handler. When all are taken, 8 reserved connections serve only `Shutdown`,
  `Status` and `Ping`, and refuse other requests with a retryable error (see
  [daemon-failure-handling](daemon-failure-handling.md)). Each request line is
  limited to 4 MiB. Reading the request and writing the reply each have a
  30-second timeout, or 1 second on a reserved connection.[^connections]
- The daemon caches the store, tokenizer, and optional embedder by
  `ResourceKey = (ground_dir, model, quantized, enabled)`. It reuses a
  matching key and builds resources for a new directory on first use
  under a per-key lock. Different embedding settings for a directory
  already in use return `embedding store mismatch`.[^resources] The
  cache has no idle eviction (see [[ort-arena-retention]]).
- Each store runs one embedding call at a time. An indexing call holds at most
  four passages, and at most one stands in front of a query, so a query never
  waits for a bulk index. Different stores can embed in parallel.[^embedding] See
  [blocking-inference-offload](blocking-inference-offload.md) (#219)
  and #216's separate client deadlines by request class.[^deadlines]

[^connections]: `crates/hallouminate-daemon/src/server.rs` (`MAX_CONCURRENT_CONNECTIONS`, `RESERVED_CONNECTIONS`, `serve_on_listener`, `handle_connection`); `crates/hallouminate-daemon/src/framing.rs:4-13`.
[^resources]: `crates/hallouminate-daemon/src/state.rs:300-320,398-411,985-993,1021-1041` (`ResourceKey` and `resources_for_with_initializer`).
[^embedding]: `crates/hallouminate-adapters/src/lance.rs` (`EmbedQueue`, `PASSAGE_SLICE`, `run_embedding_blocking`).
[^deadlines]: `crates/hallouminate-daemon/src/client.rs:580-597`.

_Source: multi-instance concurrency audit, `.cheese/concurrency-audit/notes.md` (branch `claude/fix-concurrency`) · Updated: 2026-07-30 · Supersedes: —_


Catch-up split (2026-09-09): `dispatch::catch_up_corpus` holds only the per-corpus lock while it scans the filesystem, lists stored files, and plans.
It acquires the global write lane through a caller-supplied closure (`DaemonState::acquire_write_lane` → `backpressure::acquire_lane`) only when the plan is non-empty, immediately before `apply`.
A no-work scan never touches the lane, so a slow scan of one corpus no longer blocks writes to other corpora.
The per-corpus lock held across scan and apply keeps the plan valid; every corpus writer (`handle_index`, `handle_add_markdown`, `watch::spawn_registration_catch_up`, boot `catch_up_index`) still takes the corpus guard first and the global write lane only when the plan mutates ([performance-catch-up-write-lane-001](../../docs/adr/performance-catch-up-write-lane-001.md)).
Hard debt in the watcher pass (2026-12-29): `spawn_registration_catch_up` runs `plan_catch_up` and `apply_catch_up` itself and checks debt between them, because a first `ground` waits for that pass (`search.cold_wait_ms`).
The pass used to wait at the debt gate before its scan, so a first search took the full 10 s even when the index was current.
Now an empty plan ends the pass at once. A non-empty plan under Hard debt ends in `WatchRegistry::defer_catch_up`, which releases the search, the corpus lock and the admission slot. The pump polls debt on its retry timer and calls `release_deferred` when debt drops below Hard. A deferred corpus is not scanned at the reconcile ticks in between, because that reading would compete with maintenance.
Invariant: no caller waits on Hard debt while it holds a corpus lock. Boot `catch_up_index` still passes the gate before its lock.
Each pass logs its phase times as `watcher: catch-up pass finished`, at `info` from 1 s.
`handle_index` is not split: it calls the domain `index_corpus` directly and does not have the scan/plan/apply shape.
Tests: `catch_up_slow_scan_does_not_hold_write_lane`, `catch_up_scan_in_flight_blocks_same_corpus_guard`, `catch_up_apply_holds_lane_until_released`, `catch_up_no_work_never_acquires_the_lane` in `state.rs`.

Watcher-pump wake contract (2026-09-09): `WatchRegistry` signals the pump with `notify_one()` (`signal_changed`), not `notify_waiters()`.
The pump is the single consumer, and the permit survives a signal that fires while the pump is not parked in its `select!` (spawned but not yet polled, or busy in `reconcile`/a change batch).
With `notify_waiters` a runtime-discovered corpus could wait a full `reconcile_interval_secs` (3600 s in tests) for its watch install and catch-up. Regression: `registry_signal_wakes_pump_before_it_is_first_polled`.


## Inference idle policy

The idle-exit clock ignores cheap polling traffic. Successful `ground`, `index`, and `add_markdown` RPCs restart its window.[^idle-policy]
Dispatch errors keep the window. Watcher and boot catch-up restart it only when `ApplyStats::embeddings_inserted > 0`.
No-op, delete-only, cleanup, and failed passes keep the window. Every external request still updates its work-class clock for maintenance deferral.
Connection guards protect in-flight work from idle exit. Crossencoder acquisition and guard drop independently stamp the idle clock.
A timed-out rerank can stamp the clock when its blocking task finishes. No embedder guard stamps the daemon clock.[^idle-policy]

This policy permits memory reclamation under a polling fleet. It does not impose a memory limit during continuous inference.
The next request after exit still pays eager baseline-model startup. Lazy startup is a separate change.[^idle-policy]

[^idle-policy]: `docs/adr/daemon-idle-exit-004.md:5-9`; `crates/hallouminate-daemon/src/server.rs::idle_clock_for_response`; `crates/hallouminate-daemon/src/watch/mod.rs::process_change_batch`.

_Source: landed PRs #525 and #527 · Updated: 2026-09-23 · Supersedes: every completed request restarts the idle window._
