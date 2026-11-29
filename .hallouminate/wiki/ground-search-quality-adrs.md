---
status: reviewed
last_verified: 2026-10-06
confidence: high
sources:
  - https://github.com/paulnsorensen/hallouminate/issues/288
  - https://github.com/paulnsorensen/hallouminate/pull/290
  - https://github.com/paulnsorensen/hallouminate/issues/589
  - https://github.com/paulnsorensen/hallouminate/issues/288#issuecomment-5067055379
  - https://github.com/paulnsorensen/hallouminate/issues/288#issuecomment-5067055531
  - https://github.com/paulnsorensen/hallouminate/issues/288#issuecomment-5067055759
  - https://github.com/paulnsorensen/hallouminate/issues/288#issuecomment-5067055988
  - https://www.anthropic.com/engineering/contextual-retrieval
---
# Ground search quality ADRs

These five decisions define the issue #288 design. PR #290 shipped the retrieval/display, worktree-identity, schema-migration, and evaluation portions (ADR-001/002/003, and the ADR-004 eval gate); the ADR-004 reranker default stayed opt-in and the ADR-005 LLM-context layer remains deferred to #284.[^spec]

## ADR-001 — Index search_text, display text

Status: shipped in #290 (schema v4).

Decision: Preserve text as the rendering authority under its current preparation contract. Build deterministic search_text from heading breadcrumb + file summary + footnote-stripped body, and use it for embedding, FTS, and FM.[^spec]

Evidence: RRF is magnitude-blind, while Sourcegraph's BM25F work shows that structural separation prevents incidental path/symbol fields from dominating. Applying that principle to footnotes is a reasoned adaptation, not a directly documented footnote standard.[^fusion][^literal]

Rejected: weight retuning leaves all inputs polluted; footnote-only chunk splitting changes boundaries; BM25F-only weighting repairs neither embeddings nor FM; replacing display text changes the snippet and footnote contract.

Consequences: schema v4 and every search index rebuild. “Verbatim” means unchanged display behavior unless implementation explicitly revises the existing claim-comment stripping rule.

## ADR-002 — Key corpora by name plus canonical root

Status: shipped in #290 (`CorpusKey`, `crates/hallouminate-domain/src/common.rs:45`).

Decision: Introduce an identity equivalent to CorpusKey { name, canonical_root }, canonicalized via canonicalize_or_passthrough(expand_tilde(..)); persist root and apply name-plus-root predicates to every store operation.[^spec]

Evidence: #215 made deletes root-safe, yet name-only search still combines sibling-worktree rows. Diverged worktrees must not answer with one another's content.[^worktree]

Rejected: git-common-directory identity merges branches; name-only identity preserves duplicates; main-checkout resolution discards worktree-local semantics; post-search dedup may hide conflicts and choose the wrong version.

Consequences: worktrees own distinct rows; storage grew until retired-root GC shipped in #304 (tracked by #286). Deliberate multi-root corpora union root-scoped queries with per-hit provenance.

## ADR-003 — Rebuild older derived schemas automatically

Status: shipped in #290; amends the prior fail-loud stale-schema convention. Extended to per-request `[storage].ground_dir` override stores by #589. Since #612, a repo layer cannot override `storage.ground_dir` (it is baseline-only), so in practice every request uses the boot `ground_dir`. A request can still open a second store handle on that directory when its resource key misses (see the per-request path below).

Decision: Version < 4 logs, recreates the derived chunks table, and runs catch-up indexing; = 4 opens normally; > 4 remains fatal.[^spec]

Evidence: Filesystem Markdown is canonical and Lance rows are reconstructible, while both new columns change index construction.[^filesystem]

Rejected: manual reindex creates avoidable broken-start states; fail-on-older wastes safe reconstructibility; in-place migration is more complex than authoritative rebuild; opening newer schemas is unsafe.

Consequences: first open may spend minutes re-embedding large corpora; migration must be observable and preserve the existing newer-schema failure.

### Amendment (#589) — boot rebuilds inline, request stores refill through catch-up

Stale-schema recovery for a ground store has two paths, and only boot reindexes inline.[^589]

- **Boot** (`DaemonState::open_with_owner` → `check_ground_dir`, `open_boot_store`): a store older than the build moves to `<ground>.bak-v<N>`, and every effective corpus reindexes before the daemon serves and before the watchdog arms. A failed move leaves the stale store in place and fails boot. A failed open or reindex removes the partial store, keeps the backup, and fails boot; the next start opens a fresh store, and boot `catch_up_index` refills it.
- **Per request** (`resources_for_with_initializer`, a request whose resource key `{ground_dir, model, quantized, enabled}` misses the boot key; #612 made `storage.ground_dir` baseline-only, so a repo config reaches this path only through a different `[embeddings]` model, `quantized`, or `enabled` value): validation runs first, then embedder and tokenizer init, so an init failure leaves the stale store in place. Then the stale store moves aside, a fresh empty store opens with no in-request reindex, and the request calls `watch_registry().mark_reconcile_due_all()`. The watcher's admitted catch-up (`catch_up_corpus`: debt gate, corpus lock, write lane) refills the store, so the first request can return partial results with an `index-coverage` warning.

Why the request path does not reindex: a multi-minute rebuild inside a request stalls the watcher pump heartbeat past `watchdog_stall_secs` (default 300 s, then a process abort). It also holds the single write-lane permit when `add_markdown` or `delete_markdown` triggers it, and it bypasses debt backpressure.

Supporting rules: a per-ground-dir lock (`ground_dir_locks`) serializes check, move, and open, because two `ResourceKey`s with different embedding settings can name one dir. Boot and each per-request store open prune `<ground>.bak-v<N>` backups older than `STALE_BACKUP_MAX_AGE` (about 30 days).

### Migration receipt and recovery

The stale-store move is crash-safe. A receipt is written before any entry moves, so the next start can always roll back or confirm the move.[^migration]

Paths: the stage is `<ground>/.migration-stage` with `next` and `previous` inside it. The receipt is `.migration-published` for a request move and `.migration-rebuild` for a boot move. The backup is `<ground>.bak-v<N>`.

`move_stale_store` runs in this order:

1. Bail if the stage or either receipt already exists.
2. Create the stage and `next` with mode 0700.
3. Write the receipt with `create_new` and mode 0600. It holds the version and the stage, `next`, and prior-backup identities. Sync it.
4. Move each managed store entry into `next`.
5. Move an old backup to `previous`.
6. Rename `next` to the backup path, and sync.

On error, the function rolls back the moves and removes the receipt and the stage. On success, it logs "moved stale ground store aside; recoverable until pruned".

At open, `check_ground_dir` calls `recover_interrupted_migration`, then `verify_published_migration`. Recovery decides in this order:

- Both receipts present: fail as ambiguous.
- No stage: nothing to do.
- A receipt but no `next`: the move is published. Keep it.
- A valid receipt: check the stage identity, and restore `previous` to the backup path. Fail if that backup path already exists.
- A receipt that does not parse: a torn receipt beside an empty `next` and no `previous` is from before the first move, so recovery discards it. Otherwise recovery fails and keeps the data.
- No receipt but a `previous`: fail with "recover it manually".

Then recovery moves each `next` entry back to the active dir. It fails if the active entry exists. It removes the receipt before `next` and the stage, and logs warn "rolled back an interrupted store migration".

[^migration]: `crates/hallouminate-daemon/src/state.rs:1990-2137` (`move_stale_store`); `state.rs:1823-1936` (`recover_interrupted_migration`); `state.rs:1404-1405` (`check_ground_dir`); tests `recovery_discards_torn_receipt_before_any_move` and `recovery_keeps_torn_receipt_when_next_holds_entries` (`state.rs:3858-3914`), as of `c5f8e94`.

## ADR-004 — Let evaluation choose the reranker default

Status: eval gate shipped in #290; default remains opt-in — the first complete run selected `none-qualified`. Thresholds are agent-introduced. **The selection thresholds below are superseded** by [search-reliability-loop-002](search-reliability-loop-002.md), which split the two concerns: `just eval` enforces the committed production fusion baseline with no crossencoder, and `just eval-measure` reports a quality delta against the documented opt-in candidate but *never selects or enables* one. Nothing in the tree auto-flips the default any more, so read the thresholds below as the rationale for gating rather than as live mechanism.

Decision: Choose the cheapest supported candidate with absolute MRR gain >= 0.05 and added p50 <= 500 ms; if none qualifies, remain opt-in.[^spec]

Evidence: Vendors treat reranking as a latency/precision option, and adaptive-reranking research argues against unconditional work on confident queries. The present eval is saturated and cannot decide.[^rerank][^eval]

Rejected: always enabling the current model is unmeasured and slow; permanent opt-in avoids learning; choosing only by size ignores quality; confidence gating is deferred to #287 because it needs per-signal evidence.

Consequences: a failed flip is a valid result; scheduled evaluation gates regressions rather than requiring a candidate to qualify on every run.

## ADR-005 — Deterministic context now, LLM context later

Status: deterministic prepend shipped in #290; credentialed LLM context deferred to #284.

Decision: Prepend heading breadcrumb and file summary to the stripped body, and require authored sections to open self-contained. Defer credentialed 50–100-token LLM context to #284.[^spec]

Evidence: Anthropic's [Introducing Contextual Retrieval](sources/anthropic-contextual-retrieval.md) reports that chunk-specific context before embedding and BM25 indexing reduces retrieval failures; its 49% combined contextual-embedding/BM25 improvement and 67% reranked improvement are evidence for the retrieval principle, not a Hallouminate-specific guarantee.[^context][^anthropic-source]

Rejected: raw-body indexing loses document context; LLM context changes product shape; contextualized embedding models do not repair FTS/FM; breadcrumb-only context lacks document purpose.

Consequences: all signals gain stable context without credentials; [ground-search-evaluation](ground-search-evaluation.md) must detect any new summary-density bias.

Implementation note: the diagnostic keeps rerank completion separate from z-score presence because small or zero-spread pools validly omit z-scores. Ground exposes existing `rerank-timeout` and `crossencoder-unavailable` warnings so the evaluator rejects production fallbacks, and artifact writes use temporary-file-plus-rename so a hard-linked output cannot alter the committed baseline.[^implementation]

## Shared constraints

- Display text is the evidence/rendering authority; search_text and Lance rows are derived.
- Worktree isolation precedes orphan cleanup.
- The reranker flip waits for measurements.
- LLM context and confidence gating remain explicit follow-ups.[^spec]

[^spec]: [Issue #288 — embedded specification](https://github.com/paulnsorensen/hallouminate/issues/288).
[^fusion]: [RRF vs fusion research](https://github.com/paulnsorensen/hallouminate/issues/288#issuecomment-5067055379).
[^rerank]: [Reranking-default research](https://github.com/paulnsorensen/hallouminate/issues/288#issuecomment-5067055531).
[^literal]: [Literal-match density research](https://github.com/paulnsorensen/hallouminate/issues/288#issuecomment-5067055759).
[^context]: [Agent-facing retrieval research](https://github.com/paulnsorensen/hallouminate/issues/288#issuecomment-5067055988).
[^anthropic-source]: [Introducing Contextual Retrieval](sources/anthropic-contextual-retrieval.md).
[^worktree]: [worktree-corpus-identity](worktree-corpus-identity.md); [issue #215](https://github.com/paulnsorensen/hallouminate/issues/215).
[^filesystem]: [design-rationale](design-rationale.md), “Filesystem is the source of truth; LanceDB is derived.”
[^eval]: eval/README.md:75-85; [ground-search-evaluation](ground-search-evaluation.md).
[^implementation]: crates/hallouminate/tests/eval_ground_recall.rs:582-646,1124-1147; crates/hallouminate-domain/src/ground/orchestrate.rs:155-174; crates/hallouminate-daemon/src/dispatch.rs:385-417.
[^589]: [Issue #589](https://github.com/paulnsorensen/hallouminate/issues/589); `crates/hallouminate-daemon/src/state.rs` (`check_ground_dir`, `open_boot_store`, `resources_for_with_initializer`); `plugins/hallouminate/skills/wiki-reindex/SKILL.md` § Auto-heal.

_Source: issue #288 plus research comments 1–4, PR #290 (landed), issue #589 fix, and Anthropic's Introducing Contextual Retrieval · Updated: 2026-10-06 · Supersedes: the 2026-07-25 draft that marked ADR-001/002/003/005 "proposed"; the implicit "boot-only" scope of ADR-003_
