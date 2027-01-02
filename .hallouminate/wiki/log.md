# Ingest Log

## Log


- 2026-06-30 · 3f7bfad9660b4f5a · new-page · design-rationale.md · positioning (compiled-memory pattern), filesystem-truth/derived-LanceDB, non-goals (no markdown schema, no code intelligence)
- 2026-06-30 · 3f7bfad9660b4f5a · skipped-near-duplicate · daemon-and-cli.md · cross-version IPC unsupported already documented (lines 54-59)
- 2026-06-30 · 3f7bfad9660b4f5a · skipped-near-duplicate · mcp-surface.md · multi-root writes target first root only already documented (lines 107-110)
- 2026-06-30 · 3f7bfad9660b4f5a · skipped-near-duplicate · wiki-conventions.md · durable-vs-transient split + post-land cadence + query-first already documented
- 2026-06-30 · 3f7bfad9660b4f5a · skipped-near-duplicate · — · embedding-model "doc drift" is a transient task-level observation, not durable wiki knowledge
- 2026-06-30 · 3f7bfad9660b4f5a · skipped-near-duplicate · — · scaling thresholds / vector-store-optional guidance is generic LLM-wiki landscape, not hallouminate-specific (hallouminate always embeds)
- 2026-06-30 · 3f7bfad9660b4f5a · conflict-flagged · — · report states v0.1.0 / Unix-only / no published releases; repo is at v0.2.2 with release automation — maturity snapshot is stale, version status not ingested (lives in Cargo.toml/git tags)


- 2026-07-13 · f564e0b5e8058ad1 · new-page · worktree-corpus-identity.md · cross-worktree index stomping mechanism + root-scoped-deletes direction (#215) + watcher baseline-only caveat
- 2026-07-13 · f564e0b5e8058ad1 · merged · worktree-dev-gotchas.md · pointer section to worktree-corpus-identity (agents hit the trap here first)
- 2026-07-13 · f564e0b5e8058ad1 · merged · daemon-and-cli.md · Socket location gains double-daemon divergence (#218) + cold-start 30s window (#220)
- 2026-07-13 · f564e0b5e8058ad1 · merged · daemon-and-cli.md · Write-lane section gains verified caps/timeouts/ResourceKey model (2026-07-13 audit)
- 2026-07-13 · f564e0b5e8058ad1 · new-page · blocking-inference-offload.md · offload coverage map after #176; inline gaps #217, lock granularity #219
- 2026-07-13 · f564e0b5e8058ad1 · merged · ort-arena-retention.md · idle-exit starvation under fleets (#222) + rerank batch uncapped (#221)



- 2026-07-24 · db6afb639232b5c3 · new-page · ground-search-quality.md · compiled issue #288 draft spec, complete acceptance/non-goal/follow-up/risk set, and implementation locks
- 2026-07-24 · db6afb639232b5c3 · new-page · ground-search-quality-adrs.md · ADR-001…005 with rejected alternatives and research provenance
- 2026-07-24 · db6afb639232b5c3 · new-page · domain-model.md · proposed display/search text split, root-aware corpus identity, and schema-v4 semantics
- 2026-07-24 · db6afb639232b5c3 · merged · worktree-corpus-identity.md · #215 delete safety separated from #288's remaining read-isolation defect; prior rejection of per-root identity superseded
- 2026-07-24 · db6afb639232b5c3 · merged · wiki-conventions.md · self-contained retrieved-section authoring rule
- 2026-07-24 · db6afb639232b5c3 · conflict-flagged · claim-provenance-marks.md · spec word “verbatim” conflicts with current claim-comment stripping; preserved as an implementation lock, not silently blended
- 2026-07-24 · 20e9e2453d821787 · merged · ground-search-quality-adrs.md · RRF magnitude blindness and normalized-fusion/reranking alternatives compiled into ADR-001
- 2026-07-24 · 1d610416fdb5f598 · merged · ground-search-quality-adrs.md · vendor opt-in practice, small-model option, and adaptive-reranking evidence compiled into ADR-004
- 2026-07-24 · 8cdfbe193a3c43ce · merged · ground-search-quality-adrs.md · Sourcegraph BM25F structural-separation precedent and citation-specific uncertainty compiled into ADR-001
- 2026-07-24 · 817f924dcea2f858 · merged · ground-search-quality-adrs.md · Anthropic contextual-retrieval evidence compiled into ADR-005
- 2026-07-24 · 817f924dcea2f858 · merged · wiki-conventions.md · deterministic-context design translated into the self-contained section rule
- 2026-07-24 · a8b939082259c6b1 · new-page · ground-search-evaluation.md · relevance metrics, chunk assertions, latency gate, scheduled workflow, and selected production-readiness evidence
- 2026-07-24 · 1dfc05c09b4025be · merged · ground-search-quality.md · live footnote-inversion and sibling-worktree reproductions retained as the before/after contract
- 2026-07-24 · 1dfc05c09b4025be · conflict-flagged · ort-arena-retention.md · current batch cap contradicts the stale #221 gap; narrow supersession note added while #285 owns full correction
- 2026-07-24 · 1dfc05c09b4025be · skipped-near-duplicate · — · transient session/environment state omitted after durable diagnoses were merged


- 2026-08-16 · wiki-harvest-hallouminate-20260816 · merged · architecture.md · third closed boundary seam: `arrow` now sourced only via `lancedb::arrow::arrow` re-export, not declared directly, after a duplicate-arrow-major build break killed the #306 arrow-v59 bump (#356)
- 2026-08-23 · fix-285-stale-wiki-claims · merged · ort-arena-retention.md · #221 rerank-batch-uncapped gap folded into the mechanism as a landed fix (`crossencoder.rs:56`, `RERANK_BATCH_SIZE = 32`); resolves the 2026-07-24 conflict-flagged narrow note (#285)
- 2026-08-23 · fix-285-stale-wiki-claims · verified-no-change · worktree-corpus-identity.md · already records the #215 delete fix and #290 per-worktree identity re-key with historical framing preserved (landed 2026-07-24); #285's second bullet was already satisfied


- 2026-08-23 · wiki-harvest-hallouminate-20260823 · rewritten · multi-format-ingestion.md · Phase 1 shipped (0.7.0, #380): page was still "markdown-only today" but Format enum + detect_format + HandlerRegistry now route markdown/text/RST/spreadsheet; wiki corpus stays **/*.md, multi-format rides repo:NAME:corpus; prepare_file skips instead of hard-erroring; PDF/office/code still deferred
- 2026-08-23 · wiki-harvest-hallouminate-20260823 · new-page · not-found-suggestions.md · #385 zero-round-trip error enrichment: pick_corpus "did you mean" + read_markdown ancestor listing (cap 20) and strsim closest filenames (cap 3); strsim already transitive via clap
- 2026-08-23 · wiki-harvest-hallouminate-20260823 · merged · mcp-surface.md · read_markdown now defaults corpus to wiki-for-cwd and gained line_numbers/footnotes params; get_footnote removed in 0.7.0 (#384, eleven→ten tools), replaced by footnotes:"only"; not-found enrichment cross-linked
- 2026-08-23 · wiki-harvest-hallouminate-20260823 · merged · index.md · tool count eleven→ten, multi-format gloss refreshed to shipped Phase 1, added not-found-suggestions entry


- 2026-08-30 · wiki-harvest-hallouminate-20260830 · new-adr · supervisor-restart-ladder.md · documented the shared `Ladder<A>` evaluator and its separate churn and supervisor configurations; corrected the crash-loop sequence, distinguished the direct watchdog path, and recorded why restarts do not change heartbeats (#407/#408/#409, closing #387)
- 2026-08-30 · wiki-harvest-hallouminate-20260830 · fixed-stale · blocking-inference-offload.md · every citation still pointed at the pre-#273 `crates/hallouminate/src/daemon/` layout; repointed to `hallouminate-daemon`/`hallouminate-adapters` with corrected line numbers (functions moved, e.g. `run_embedding_blocking` 626→816, real `apply_batch` 939-1009→1168)
- 2026-08-30 · wiki-harvest-hallouminate-20260830 · merged · architecture.md, daemon-and-cli.md, index.md · cross-links to the new supervisor-restart-ladder page



- 2026-09-05 · aed65466a6521ab0 · merged · mcp-surface.md · Required active-checkout cwd replaces startup directory routing.
- 2026-09-05 · aed65466a6521ab0 · merged · corpus-walker.md · Root-relative patterns, ownership, and independent selection warnings.
- 2026-09-05 · aed65466a6521ab0 · merged · worktree-dev-gotchas.md · Mise shims override the pinned verification toolchain.



- 2026-09-23 · a04b1c4258c1a688 · merged · supervisor-restart-ladder.md · Record source-backed shutdown and actor-framework rejections from landed PRs #524 and #526.
- 2026-09-23 · a04b1c4258c1a688 · merged · daemon-and-cli.md · Record the OS-service rejection and inference idle policy from landed PRs #525 and #527.



- 2026-10-01 · ff7f2b737f3afff6 · merged · mcp-surface.md, not-found-suggestions.md, ground-signal-fusion-adrs.md · Record landed PR #561 batch contracts, bounded retrieval recovery, citation hints, and diagnostic counters. Nine frozen retrieval probes pass after one bounded heading repair.



- 2026-10-04 · fe76bd3da1e3c731 · merged · domain-model.md, ground-signal-fusion-adrs.md · Record landed PR #575: bounded heading and authored-content ranking, visible navigation, schema 5, and safe optional-metadata decoding. All six frozen retrieval probes pass; the daemon still reports queued reconciliation.


- 2026-10-06 · 08d6bc9aa8b975ae · merged · ground-search-quality-adrs.md · #589: ADR-003 amendment — boot rebuilds stale stores inline; per-request override stores move aside and refill through admitted catch-up; ground_dir_locks; per-open backup prune.




- 2026-10-21 · 29c3ea50f7289f79 · new-page · sources/llm-wiki-facts-layer-landscape-research.md · source page for the 2026-10-05 facts-layer landscape `/briesearch` report (no end-to-end LLM-wiki facts standard).
- 2026-10-21 · 29c3ea50f7289f79 · new-page · facts-layer-landscape.md · four layers, schema-first vs schema-emergent extraction, existing hallouminate constructs, 2026-10-05 tooling snapshot, and gaps; evidence only.
- 2026-10-21 · 2d0458886448d862 · new-page · sources/rdf-store-vs-inline-facts-research.md · source page for the 2026-10-18 deep `/briesearch` report on RDF or graph stores vs inline fact demarcation.
- 2026-10-21 · 2d0458886448d862 · new-page · facts-layer-store-evidence.md · query-language, graph-RAG, agent-memory, prompt-format, and long-context evidence; labelled inference only, no decision.
- 2026-10-21 · 29c3ea50f7289f79 · new-page · facts-layer-open-forks.md · forks Q1-Q4 recorded as open with options and evidence pointers; proposed order Q2, Q3, Q1, Q4 is unconfirmed.
- 2026-10-21 · 29c3ea50f7289f79 · merged · index.md · three facts-layer topic entries added to the curated topic list.
- 2026-10-21 · 29c3ea50f7289f79 · skipped-near-duplicate · claim-provenance-marks.md · Q4 relates to supersession marks, but no decision exists, so the page stays unchanged and the forks page links to it.
- All 16 frozen retrieval probes pass on the first write: 7 exact probes at rank 1, 9 natural or central-claim probes within the top 3.




- 2026-11-01 · 898a746602dd9471 · new-page · sources/facts-layer-extraction-supersession-research.md · source page for the 2026-11-01 follow-up deep `/briesearch` report on extraction, supersession, inline retrieval, and prior art.
- 2026-11-01 · 898a746602dd9471 · new-page · facts-layer-extraction-evidence.md · fork Q1 evidence: closed-ontology triple F1 on 2026 models, open-extraction relation sprawl, EDC canonicalization trade-off; evidence only.
- 2026-11-01 · 898a746602dd9471 · new-page · facts-layer-supersession-evidence.md · forks Q3/Q4 evidence: statement-model change mechanisms and STALE results on 2026 models; evidence only.
- 2026-11-01 · 898a746602dd9471 · merged · facts-layer-store-evidence.md · new section on fact text inside embedded chunks (metadata-prefix study, contextual retrieval, local embed-text facts).
- 2026-11-01 · 898a746602dd9471 · merged · facts-layer-landscape.md · memory-product update behavior (Mem0 add-only, Graphiti, Basic Memory) and new coverage gaps.
- 2026-11-01 · 898a746602dd9471 · merged · facts-layer-open-forks.md · one new evidence line per fork; all four forks stay open.
- 2026-11-01 · 898a746602dd9471 · merged · index.md · two facts-layer evidence entries added to the curated topic list.
- All 11 frozen retrieval probes pass on the first write: 3 exact probes at rank 1, 8 natural or central-claim probes within the top 3.


- 2026-11-22 · wiki-harvest · merged · multi-format-ingestion.md · added the shipped `Json` and `Jsonl` formats (#543).
- 2026-11-22 · wiki-harvest · merged · index.md · listed daemon-version-skew; corrected the PDF and multi-format glosses.


- 2026-11-30 · windows-stack-landing · new-page · windows-support.md · the Windows port after PRs #621 to #624: named-pipe transport, busy-pipe rule, file system rules found by Windows CI, the required Windows job, fixture rules, and release packaging.
- 2026-11-30 · windows-stack-landing · merged · index.md · listed windows-support.


- 2026-12-07 · 028525276df34fda · merged · mcp-surface.md · Record landed PRs #878, #879, #881, and #882: the 1,500-character cap on the `ground` description, the consumer loop in the server instructions, the 5-file and 2-chunk `ground` defaults with the old-baseline config gotcha (#893), and the `paths` output mode.
- 2026-12-07 · 028525276df34fda · merged · daemon-and-cli.md · Record landed PR #880: the order in which a daemon respawn resolves a binary that an npm upgrade replaced.

- 2026-12-07 · dependency-logjam-prevention · new-page · dependency-update-policy.md · the December 2026 advisory log-jam, the bans-only required deny check, the non-blocking advisories job, the re-check issue, the Renovate security and lockfile settings, and Dependabot limited to security updates.
- 2026-12-07 · dependency-logjam-prevention · merged · index.md · listed dependency-update-policy.

- 2026-12-28 · scope-windows-verification · merged · windows-support.md · the Windows CI job runs only for Windows-affected code, on pull requests and on pushes to `main`; the daily run is the backstop.

- 2027-01-01 · 0ecb0123671a0268 · new-page · sources/code-embeddings-steel-thread-retrieval.md · Agent studies, candidate recall and scale evidence
- 2027-01-01 · afe05b8075f5aed8 · new-page · sources/benchmark-search-threads-domain-modeling.md · Public answer keys and their limits
- 2027-01-01 · fa7c447709c14ff2 · new-page · sources/benchmark-sizes-and-model-calls.md · Workload counts, downloads and inference boundaries
- 2027-01-01 · afe05b8075f5aed8 · merged · ground-search-evaluation.md · Current 73-query gate and historical 26-query proposal
- 2027-01-01 · 0ecb0123671a0268 · new-page · code-embedding-selection.md · Local and hosted candidates, training and runtime limits
- 2027-01-01 · afe05b8075f5aed8 · new-page · agent-grep-control.md · Interactive grep, matched arms and behavior rubrics
- 2027-01-01 · fa7c447709c14ff2 · new-page · retrieval-benchmark-planning.md · CI tiers, working-set constraints and runtime estimates

- 2027-01-01 · 46e3d65790c4f8e5 · merged · sources/benchmark-sizes-and-model-calls.md · Distinguish raw Godot rows from unique IDs and follow upstream duplicate handling
- 2027-01-01 · 46e3d65790c4f8e5 · merged · ground-search-evaluation.md · Separate saved evaluation timings from CI duration
- 2027-01-01 · 46e3d65790c4f8e5 · merged · retrieval-benchmark-planning.md · Local Godot runtime calibration, shortlist bias and CI estimates

- 2027-01-01 · cc0de9fcfd3fc17e · merged · retrieval-benchmark-planning.md · Full Godot CPU indexing time, client deadline and unchanged store reuse

- 2027-01-02 · dfcd129fa7e197b6 · merged · ground-search-evaluation.md · Separate the 85-query catalog baseline from the historical 73-query results.
