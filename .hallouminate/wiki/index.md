# hallouminate wiki — index

This wiki is what an LLM working in the `hallouminate` repo writes to and
reads from when it wants to remember things across sessions. It lives at
`.hallouminate/wiki/` and is indexed as the `repo:hallouminate:wiki`
corpus, separate from the source-code corpus (`repo:hallouminate:corpus`)
and the per-session reports under `.cheese/` (corpus `cheese-local`).

## Topics

- [architecture](architecture.md) — five-crate sliced-bread workspace (app, daemon, config, domain, adapters), dependency direction, entry points.
- [blocking-inference-offload](blocking-inference-offload.md) — which CPU-bound daemon paths hop off tokio workers, and how a fair queue keeps searches from waiting behind indexing (#217, #219).
- [build-channel-paths](build-channel-paths.md) — how the `HALLOUMINATE_RELEASE_CHANNEL` marker splits release and dev builds into `hallouminate` and `hallouminate-dev` paths and sockets, what stays shared, and the release guard (#790).
- [claim-provenance-marks](claim-provenance-marks.md) — inline `<!--claim:STATUS-->` marks parsed at index time, stored per chunk in Lance and surfaced in `ground`; how they differ from page-level frontmatter.
- [code-aware-chunking](code-aware-chunking.md) — deferred/future-phase plan for tree-sitter source-code indexing (not shipped today).
- [config-layering](config-layering.md) — XDG baseline plus repo-layer merge; how a single daemon serves many repos.
- [corpus-walker](corpus-walker.md) — gitignore-aware corpus walking and the explicit-root opt-in escape hatch.
- [daemon-and-cli](daemon-and-cli.md) — why there's a daemon, the JSON-line socket protocol, the CLI subcommand surface.
- [daemon-canonical-identity-001](daemon-canonical-identity-001.md) — why the default daemon socket is resolved from the OS account record instead of `XDG_RUNTIME_DIR` (#320).
- [daemon-canonical-identity-002](daemon-canonical-identity-002.md) — the one discovery seam every client and lifecycle command shares, and the retired legacy XDG probe (#323).
- [operation-outcome-record-001](operation-outcome-record-001.md) — why operation outcomes and stage timing go to a dedicated local log, not to OpenTelemetry or the tracing log (#454, #456; implemented 2026-11-29 in #755).
- [operation-outcome-record-002](operation-outcome-record-002.md) — why one call writes a daemon row and a client row joined by `request_id`.
- [operation-outcome-record-003](operation-outcome-record-003.md) — why every MCP tool response carries the `request_id` and no timing block.
- [daemon-version-skew](daemon-version-skew.md) — how `serve` compares build identities with a running daemon: restart only an older one within a channel, restart on any mismatch across nightly and release (#744).
- [daemon-canonical-identity-003](daemon-canonical-identity-003.md) — store-lock owner diagnostics: what the `store.lock` metadata names, and why a second advisory guard proves it is current.
- [daemon-canonical-identity-004](daemon-canonical-identity-004.md) — why the default daemon socket is one per build channel, so a dev build never adopts or restarts the installed daemon (#790).
- [daemon-failure-logging](daemon-failure-logging.md) — the failure logging contract: one daemon event per error response, the level per error kind, control-character escaping, and the client-side failure events (#789).
- [debt-observed-test-isolation](debt-observed-test-isolation.md) — why the process-wide `debt::OBSERVED` static makes any Hard-recording test break concurrent maintenance-defer tests.
- [dependency-update-policy](dependency-update-policy.md) — why the required `deny` check runs only bans: the December 2026 advisory log-jam, the non-blocking advisories job, the re-check issue, Renovate's security path and lockfile maintenance, and Dependabot limited to security updates.
- [design-rationale](design-rationale.md) — what hallouminate deliberately *is* and *isn't*, and why — the "why this design not that one" page.
- [domain-model](domain-model.md) — the `search_text`, root-aware `CorpusKey`, and schema-v4 model that shipped in #290 (issue #288's design).
- [eval-baseline-rg-provenance-adrs](eval-baseline-rg-provenance-adrs.md) — why the eval was re-baselined with the divergence unexplained, and why ripgrep's version is recorded but never enforced.
- [eval-harness-gotchas](eval-harness-gotchas.md) — operational traps running the ground-retrieval eval: embedded ripgrep and historical runner failures, the warning-code taxonomy three crates own, the discarded warmup sweep, and ETXTBSY in parallel tests.
- [facts-layer-extraction-evidence](facts-layer-extraction-evidence.md) — research evidence for fork Q1: closed-schema extraction accuracy on 2026 models, open-extraction relation sprawl, and the canonicalization trade-off.
- [facts-layer-landscape](facts-layer-landscape.md) — research evidence: no end-to-end standard for an LLM-wiki facts layer; the four layers (workflow, markdown fact syntax, formal fact models, construction methods) and a 2026-10-05 tooling snapshot.
- [facts-layer-open-forks](facts-layer-open-forks.md) — the four open (undecided) facts-layer design forks: extraction method, where facts live, statement model, and time model.
- [facts-layer-store-evidence](facts-layer-store-evidence.md) — research evidence on whether an RDF or graph store helps modern LLMs more than inline fact demarcation; structure helps, the store technology does not carry the gain.
- [facts-layer-supersession-evidence](facts-layer-supersession-evidence.md) — research evidence for forks Q3 and Q4: how statement models mark a changed fact, and STALE results for outdated memories on 2026 models.
- [ground-search-evaluation](ground-search-evaluation.md) — discriminative file/chunk relevance metrics, latency thresholds, small-reranker comparison, and scheduled regression gate.
- [ground-search-quality](ground-search-quality.md) — issue #288's spec, shipped in #290: indexed-text cleanup, worktree isolation, eval-gated reranking (default stayed opt-in), and authoring context.
- [ground-search-quality-adrs](ground-search-quality-adrs.md) — five decisions and their research basis for issue #288; ADR-001/002/003/005 shipped in #290, ADR-004's reranker default stayed opt-in.
- [ground-signal-fusion-adrs](ground-signal-fusion-adrs.md) — the post-#290 ranking audit: why weighted RRF over four peer signals moved into the domain layer, why the shipped 0.5/0.5 literal weights were kept, and why the literal signals only reorder the FTS/vector pool.
- [log](log.md) — append-only ingest log: what each wiki-ingest run wrote, merged, skipped as a near-duplicate, or flagged as conflicting, and why.
- [lancedb-adapter-notes](lancedb-adapter-notes.md) — how `lance.rs` uses the `lancedb` crate, why 0.38 to 0.40 failed to compile with default features before the 0.41 bump merged, the exhaustive `IndexType` match, the unverified first-create crash-recovery risk (#682), and the ranked backlog of unused lancedb features (scalar indexes, scan projection, explicit distance type).
- [macos-ci-runs-only-on-main](macos-ci-runs-only-on-main.md) — why the macOS CI leg runs only on `main`, on the daily schedule, on a manual run, or on a PR with the `ci:macos` label, the aggregate required check, the 2026-11-26 to 2026-11-29 red streak, and the macOS portability rules.
- [maintenance-compaction-index-deltas](maintenance-compaction-index-deltas.md) — why `maintain` merges index deltas before compaction: per-batch ANN deltas split every compaction bin, so Hard debt never drained (issue #463).
- [mcp-surface](mcp-surface.md) — the ten MCP tools the LLM uses to author and search wikis, including `add_markdown`'s surgical edit modes and the multi-root read/write asymmetry.
- [multi-format-ingestion](multi-format-ingestion.md) — the shipped per-format dispatch (markdown, text, RST, spreadsheet, PDF, JSON, JSONL), why the wiki corpus stays markdown-only, and what (office, code, OCR) is still deferred.
- [not-found-suggestions](not-found-suggestions.md) — how an unknown-corpus error and a `read_markdown` path miss self-enrich with `strsim` closest-match hints so a caller recovers in zero extra round trips.
- [office-prose-extraction](office-prose-extraction.md) — deferred/future-phase plan for .docx/.pptx/.odt prose extraction (not shipped today).
- [operations-log-implementation](operations-log-implementation.md) — the operations log as built in #755: the daemon row queue and writer thread, synchronous client rows, flush at exit, the size cap, torn-row repair, and which calls write rows.
- [ort-arena-retention](ort-arena-retention.md) — why session eviction never reclaimed embedder memory: upstream ONNX Runtime BFCArena retention; superseded by daemon idle-exit.
- [ort-coreml-device-policy](ort-coreml-device-policy.md) — why every ONNX session sets `PreferCPU`: `ort` rc.15's default policy runs the embedder on CoreML on macOS (~21 GB); the placement test and the Renovate hold that guard it.
- [pdf-ocr-ingestion](pdf-ocr-ingestion.md) — shipped text-layer PDF extraction with `page:N` breadcrumbs and its failure policy; OCR for scanned pages stays deferred.
- [per-process-log-files](per-process-log-files.md) — one text log file per process (`daemon.log`, `serve-<pid>.log`, `cli-<pid>.log`), rotation, retention, the legacy `hallouminate.log` grace period, and the stderr fallback (#788).
- [racy-mtime-smudge](racy-mtime-smudge.md) — why stored file mtimes are deliberately smudged by one millisecond at the write seam rather than fixing the equality gates.
- [release-ceremony](release-ceremony.md) — release-flow gotchas the scripts don't tell you, learned cutting real releases.
- [search-reliability-loop-001](search-reliability-loop-001.md) — ADR-001: verify authored knowledge with retrieval probes frozen *before* drafting, and give durable external research its own corpus-local source page.
- [search-reliability-loop-002](search-reliability-loop-002.md) — ADR-002: separate the production regression gate (`just eval`) from reranker measurement (`just eval-measure`); supersedes ground-search-quality ADR-004's selection thresholds.
- [search-reliability-loop-003](search-reliability-loop-003.md) — ADR-003: rerank the indexed `search_text` while `SearchHit.text` stays the display/evidence contract.
- [search-reliability-loop-004](./search-reliability-loop-004.md) — ADR-004: identify wiki-ingest source pages by canonical URL or slug; a source-title miss is a warning, measured periodically.
- [search-reliability-loop-005](./search-reliability-loop-005.md) — ADR-005: a wiki-ingest identity miss merges duplicate pages or ends as a warning, never a rollback; a URL clash merges duplicates or gives each source a distinct URL.
- [sources/](sources/index.md) — corpus-local source pages for durable external research, each with a fixed indexed identity spine (title, URL, attribution, limitations).
- [daemon-failure-handling](daemon-failure-handling.md) — what the daemon does when a task crashes, work is slow, or the process freezes: one heartbeat, an abort only for a frozen process, and warnings plus `daemon status` for everything else.
- [daemon-memory-limits](daemon-memory-limits.md) — why a busy Linux daemon grew to 6 to 10 GB and what limits it now: LanceDB cache limits for each store, jemalloc on Linux, a system call that returns freed memory on macOS, the measurements on each platform, and the rejected alternatives.
- [supervisor-restart-ladder](supervisor-restart-ladder.md) — superseded by daemon-failure-handling; why the escalation ladder and the per-task heartbeats are gone.
- [tracing-callsite-interest-test-gotcha](tracing-callsite-interest-test-gotcha.md) — why a `tracing` capture test misses events under parallel `cargo test` but passes under nextest; fixed by PR #838.
- [watcher-batched-reconcile-adr](watcher-batched-reconcile-adr.md) — why watcher reconciliation batches native path changes and retains registrations after stream failure.
- [wiki-conventions](wiki-conventions.md) — how to author entries in *this* wiki without contradicting the indexer's expectations.
- [windows-support](windows-support.md) — the Windows port (#621 to #624): the named-pipe transport behind a marker file, the busy-pipe rule, the Windows file system rules that broke Unix-shaped code, the required Windows CI job, test fixture rules, and release packaging.
- [worktree-corpus-identity](worktree-corpus-identity.md) — #215's root-scoped delete fix, the #290 root-aware identity that closed the sibling-worktree search leak, and #304's retired-root garbage collection.
- [worktree-dev-gotchas](worktree-dev-gotchas.md) — environment traps for agents in isolated worktrees: tilth edits leaking to the parent repo, and `/tmp` scratch builds (disk quota, cargo wrapper exit 134).
- [worktree-index-provisioning-adr](worktree-index-provisioning-adr.md) — four decisions for index-on-discovery: the retired provisioner task, file-level vector reuse by `content_hash`, the root-GC non-goal, and the durable `WatchRegistry` with bounded reconciliation (#427, #461).

## How to use this index

`index.md` is a table of contents, not a topic. Add new pages to the
list above (alphabetical inside the list), keeping a one-line gloss per
entry. Anything substantive belongs in a topic file.

If you read this index and don't see the topic you need, run
`list_files` against the `repo:hallouminate:wiki` corpus first — the
index may be out of date relative to the directory.
