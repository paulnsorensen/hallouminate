---
status: reviewed
last_verified: 2026-12-29
confidence: high
sources:
  - https://github.com/paulnsorensen/hallouminate/issues/217
  - https://github.com/paulnsorensen/hallouminate/issues/219
---
# Blocking-inference offload — coverage map

Which CPU-bound work hops off tokio worker threads, and which still runs
inline. Coverage is now **complete**: the model load, single-file reindex,
and the two hottest inference paths (#217) are wrapped; the per-key embedder
lock issue (#219) is also resolved — see below.

Paths below are post-#273: the daemon lived in `crates/hallouminate/src/daemon/`
at the time #217/#219 landed, and now lives in its own `hallouminate-daemon`
crate (see [architecture](architecture.md)). Citations here point at the
current crate layout, not the historical one.

## Wrapped (safe)

- Model load: `Embedder::try_new` under `spawn_blocking` in `init_embedder`
  (`crates/hallouminate-daemon/src/state.rs:67`).
- Single-file reindex (add_markdown path): `index_single_file[_with_content]`
  (`crates/hallouminate-daemon/src/dispatch.rs:1309,1325`) wrap the
  content-hash/plan/apply work in `block_in_place`
  (`crates/hallouminate-daemon/src/dispatch.rs:1352`). Note the doc comment:
  `block_in_place` panics on a current-thread runtime — tests of these paths
  must use the `multi_thread` flavor.
- Crossencoder rerank: `rerank_with_timeout` wraps in `spawn_blocking` with an
  explanatory comment (`crates/hallouminate-domain/src/ground/orchestrate.rs:13-27`) —
  the precedent the remaining gaps should copy.
- Filesystem ops in handlers (`read_no_follow`, `atomic_write_no_follow`, …)
  use `spawn_blocking` throughout `crates/hallouminate-daemon/src/dispatch.rs`
  (e.g. lines 607, 805).

## Inference offload (#217 — resolved)

Both hot embedding paths named in #217 — bulk-index (passage) and
ground-query embedding — are adapter-owned and no longer inline on tokio
workers. Bulk index (`LanceStore::embed_content`) and ground query
(`LanceStore::retrieve_signals_with`) both route through the private
`run_embedding_blocking` helper, which wraps the actual
`EmbedBatch::embed_batch` call in `tokio::task::spawn_blocking`. All three
live in `crates/hallouminate-adapters/src/lance.rs`. Neither call site embeds
inline on a tokio worker.

Worst-case worker starvation from a burst of embeds is resolved by this
offload — the embed work runs off the tokio worker pool. The remaining
failure mode, a client stuck waiting on a wedged daemon, is bounded by the
client-side per-class RPC timeouts added for #216 (`timeout_for`,
`crates/hallouminate-daemon/src/client.rs:232`).

## Lock granularity (#219 — resolved)

A query embedding waits for at most one small passage slice. `embed_content`
(`crates/hallouminate-adapters/src/lance.rs`) sends passages to the model
`PASSAGE_SLICE` (4) at a time, and each slice calls `run_embedding_blocking`
on its own.

Releasing the model between calls is not enough, for two reasons. The model's
`std::sync::Mutex` is not fair, so an indexing loop can take it again before a
waiting query. Several writers can also embed at once, because `prepare_batch`
runs without the write gate. `EmbedQueue` therefore holds two fair
`tokio::sync::Mutex` locks:

- `turn` is held for one model call. Callers that wait on it are served in
  arrival order.
- `passages` is taken before `turn` by passage calls only. At most one passage
  call stands in front of a query, and a query can overtake the passage calls
  that still wait on `passages`.

The blocking task owns both guards, so a dropped caller does not free the line
while its model call still runs.

The slice size comes from measurements with bge-small on CPU: one call took
about 0.1 s at 4 passages and 1 s at 32, and small calls cost no throughput.
`embed_content` also orders passages by length before it slices them, because
fastembed pads each call to its longest text. Vectors return to their chunk
order.

Before this design, one `embed_batch` call held the lock for a whole file
group (up to 16 files), and fastembed's 32-text batches ran inside that call.
Searches took seconds during indexing.

See also: [ort-arena-retention](ort-arena-retention.md) for why resident
arena memory makes process topology matter,
[daemon-and-cli](daemon-and-cli.md) for the request-concurrency model, and
[daemon-failure-handling](daemon-failure-handling.md) for why a stuck
`spawn_blocking` task does not stop the daemon, and when `daemon status`
shows it.

_Source: multi-instance concurrency audit, `.cheese/concurrency-audit/notes.md` (branch `claude/fix-concurrency`) · Updated: 2026-12-29 · Supersedes: —_
