---
status: reviewed
last_verified: 2026-07-29
confidence: high
sources:
  - https://github.com/paulnsorensen/hallouminate/pull/314
---
# Eval harness gotchas

Operational traps in the ground-retrieval eval harness
(`crates/hallouminate/tests/eval_ground_recall.rs`, `.github/workflows/eval.yml`,
`eval/baseline.json`) that cost real debugging time and are not visible from
reading the harness alone. This page is about *running* the harness; the
forward-looking design for the evaluation itself lives in
[ground-search-evaluation](ground-search-evaluation.md).

## ripgrep is a hard runtime dependency of the eval job

The eval harness measures a fused retrieval signal that includes a ripgrep
lexical pass, so `rg` must be installed wherever the eval runs. Production
resolves it with a bare `Command::new("rg")` (`crates/hallouminate-domain/src/search/ripgrep.rs:111`)
— PATH-resolved and unversioned.

`.github/workflows/eval.yml` never installed it. The `ubuntu-24.04` hosted image
does not ship `rg`, and unlike `ci.yml` — which has installed it since the
ripgrep signal landed and documents it as a hard dependency — the eval workflow
had no install step. Every CI run of the weekly job before PR #314 therefore
measured with a **silently degraded (empty) ripgrep signal**, while still
reporting a number.

`<certain>` — the first scratch harvest run failed with `rg --version: No such
file or directory`, which is how the gap was found at all.

**Consequence:** any eval measurement taken before PR #314 is suspect, including
the divergence that triggered the whole investigation. When adding a new eval
runner or workflow, install `rg` explicitly; nothing in the harness fails at
setup time if you forget.

## The degraded-signal gate denies by default over a vocabulary three crates own

`ensure_signals_intact` decides whether a sweep is measurable at all by
inspecting `GroundResponse.warnings`. The trap is that `Warning`
(`crates/hallouminate-domain/src/ground/types.rs:126`) carries only a `String`
code — no kind, no severity — while the codes themselves are emitted from three
different crates:

| Class | Codes | Emitted at |
| --- | --- | --- |
| Degraded signal (must fail the eval) | `ripgrep-unresolved`, `ripgrep-unparseable`, `ripgrep-failed`, `ripgrep-timeout` | `hallouminate-domain/src/search.rs:171,187,372,386` |
| Rerank fallback (judged by `rerank_completion`) | `rerank-timeout`, `crossencoder-unavailable` | `hallouminate-domain/src/ground/orchestrate.rs:204`, `hallouminate-daemon/src/dispatch.rs:431` |
| Advisory (must **not** fail the eval) | `code-repos-empty`, `cross-repo-union`, `index-coverage` | `hallouminate-domain/src/ground/format.rs:334,368`, `hallouminate-daemon/src/dispatch.rs` (`handle_ground`: cross-repo-union + #427 coverage-warning blocks) |

The gate originally allowed only the two rerank codes and failed on everything
else, so the two advisory codes would have aborted a run. They were inert only
because the eval pins `corpus: Some(CORPUS_NAME)`, which forces `union = false`.

PR #314 inverted it to fail on the degraded set explicitly, which is safe only
because `producer_warning_codes_match_the_workspace_sources` scans
`crates/*/src` for every `code: "<literal>"` and fails when one is classified by
no set. **If you add a warning code anywhere in the domain or daemon crates,
that test tells you to classify it** — do not "fix" it by widening the advisory
list without deciding whether the code means a broken signal.

`<speculative>` the scan matches the literal `code: "` prefix, so a code built
via `format!` or held in a constant would evade it. Every construction site uses
a string literal today.

## A query that matches only frontmatter aborts the run

Ripgrep reads the whole file, but no chunk holds the frontmatter lines. When
every ripgrep hit of a query is a `title`, `description` or `tags` line, no hit
resolves to a chunk, and ground emits `ripgrep-unresolved`. The gate above then
rejects the run. The one-word query `chargeback`, which occurs only as a tag in
`eval/fixtures/wiki/shop-catalog/fct_rfnd.md`, failed this way on 2027-01-01.

Give each query at least one content word that occurs in the text of a page it
should find. Stop words and one-letter words do not count, because
`normalized_words` (`crates/hallouminate-domain/src/corpus/keywords.rs:26`) drops
them before ripgrep runs: `the chargeback` fails like `chargeback`. Do not
move `ripgrep-unresolved` to the advisory list for this: the code also reports a
ripgrep signal that is really lost. Outside the harness, `ground` shows the same
warning for such a query, although the page is found by its frontmatter.

## `run_arm` runs the sweep twice; only the second one is a measurement

`run_arm` calls `run_sweep` twice — a discarded warmup pass to absorb cold-start
cost, then the measured pass whose output becomes the artifact. Anything that
hard-fails inside `run_sweep` therefore fails on a pass whose results nobody
reads. `RIPGREP_TIMEOUT` is a flat 1 s (`hallouminate-domain/src/search.rs:115`),
so a cold, contended runner can trip it on an early warmup query and red the
weekly cron while the measured pass is entirely healthy.

The signal gate is now scoped to `SweepKind::Measured` for this reason.
`rerank_completion` still judges both sweeps deliberately: a rerank fallback
means the arm is misconfigured, which warming up does not fix.

## Latency is recorded but never compared

`compare_against_baseline` reads only `query_set_digest`, `quality.recall_at_5`,
`quality.mrr`, and each query's `top_chunk_pass`. The `latency` block in
`eval/baseline.json` is provenance, not a gate — the committed baseline's
`cold_load_ms` moved 191 → 2823 across a re-baseline with nothing failing. The
only latency assertion anywhere is the intra-artifact invariant
`warm_p50_ms <= warm_p95_ms`. Do not read a latency change in a baseline diff as
a regression the gate caught; it did not.

`ripgrep_version` (added in schema 4) is likewise recorded and never compared —
see ADR-002 in
[eval-baseline-rg-provenance-adrs](eval-baseline-rg-provenance-adrs.md).

## Tests that exec a freshly written script hit ETXTBSY under the parallel harness

A test that writes a stub executable and immediately runs it fails
intermittently with `Text file busy (os error 26)`. Rust's test harness runs
tests on parallel threads; a sibling thread's `fork` inherits the still-open
write handle to the new file, and the `execve` fails even though the script is
complete and `chmod 0755`.

`<certain>` — reproduced at roughly 1-in-7 full-suite runs while passing 5/5 in
isolation, which is exactly the shape that reads as "works on my machine".

**Workaround:** a `static EXEC_LOCK: Mutex<()>` held across write-and-exec in
*every* test in the binary that spawns a process. Guarding only the tests that
write stubs is not enough — a test that execs a deliberately missing binary
still forks first, and that fork is enough to trip a sibling. Take the guard
before the write, not just before the exec.

## The baseline is hardware-sensitive and must be measured on CI

`compare_against_baseline` allows an explicit 0.01 MRR tolerance
(`MRR_TOLERANCE`) plus a zero-tolerance per-query top-chunk ratchet. Scores
still sit on FP/SIMD-order-sensitive knife edges: identical code and
embeddings gave MRR 0.75217 on a dev machine and 0.75584 on the
ubuntu-24.04 runner (2026-09, PR #439), a 0.0037 spread the tolerance
absorbs. An up-to-date `eval/baseline.json` therefore passes `just eval`
locally, but the baseline itself must still be measured on CI — a locally
measured baseline is not guaranteed to hold on CI's FP/SIMD ordering. Use
the eval workflow's
`workflow_dispatch` input `mode=measure`, which runs
`just eval-measure-baseline` and uploads
`.context/eval-baseline-measurement.json`. That artifact already has the
baseline shape (single requested arm, no comparison, empty
timeouts/failures/errors — see `validate_baseline_artifact`), so it can be
committed as `eval/baseline.json` unchanged.

CI does not run the Jina diagnostic (`just eval-measure`). Jina reranks are
too slow for its 5s evaluation deadline, so the arm always failed on the
runner's first query (`footnote-inversion`), and every CI measure run from
2026-09 to 2026-11 was red. Measured locally on 2026-11-08 with a 60s
diagnostic deadline in a release build, Jina took p50 10.2s, p95 16.6s, and
max 23s per query. The debug test profile is slower. The daemon also loads
the crossencoder lazily inside the first rerank, under the same deadline.
Run `just eval-measure` locally when you need the Jina comparison. A local
host can also miss the 5s deadline, so set
`HALLOUMINATE_EVAL_RERANK_TIMEOUT_MS=60000` to give the Jina arm a longer
deadline. The override does not change the baseline arm.

## Absolute corpus roots once shifted the `outside-root-refused` top chunk

Absolute corpus paths are another diagnostic variable. Keep the binary, model, content, and machine fixed when testing this variable.
A September 2026 release-readiness experiment uses three fresh stores with identical frozen wiki content under different absolute roots.
The `outside-root-refused` query changes its top chunk between the expected sandbox section and `corpus-walker.md`.
A separate comparison of ripgrep 14.1 and 15.2 produces identical scores for this query.

The cause is the lexical signal tie break.
`chunk_id_for` hashes the absolute file reference and chunk ordinal.
Before 2026-09-09, `ranked_by_term_count` ordered equal term counts by chunk ID, so the ripgrep and contains-term RRF ranks depended on the absolute root.
It now orders equal counts by root-relative path, then `line_start`, then chunk ID (`crates/hallouminate-domain/src/search.rs`, `tie_break_key`).
Five diagnostic runs across three absolute roots then produce identical per-signal ranks and fused scores.
The `hallouminate::search` debug log `pre-fusion signal order` (`crates/hallouminate-domain/src/search.rs`, `signal_order_log`) prints the four pre-fusion lists; capture it at `DEBUG` to re-run this diagnosis against a copied fixture.

Consequence: the baseline of PR #439 was measured under the old hash-dependent tie order and has `outside-root-refused` at rank 1. Under the new order the query landed at rank 2 deterministically, and the baseline of PR #497 records that (expected chunk: fts 2, vector 1, ripgrep absent, contains 6; `corpus-walker.md:19`: fts 8, vector 12, ripgrep 6, contains absent; fused gap 0.0005).
The expected chunk is absent from the ripgrep list because the file's earlier lines consume the per-file `--max-count` cap — the documented per-file-versus-per-chunk limit in `search/ripgrep.rs`.
The baseline of 2027-01-01 (CI run 53182818060) replaced that one. The expected chunk of `outside-root-refused` ranks first in it, and the ratchet protects the query again.
Measure each later baseline on CI too (`mode=measure`). Do not edit the baseline locally.
Do not infer hardware or dependency drift from a baseline mismatch alone.
The earlier ADR-001 investigation concerns a different baseline divergence; its rejected path hypothesis does not exclude this later observation.

Evidence: `.cheese/research/release-retrieval-dependencies/release-retrieval-dependencies.md`; local measurements `.context/cure-ranking-path-comparison.json` and `.context/cure-ranking-rg-comparison.json`.

## lance major bumps reorder near-tie ranks; expect a re-baseline

The Aug 2026 weekly failures (MRR 0.76682 → 0.75584) came from the
lance 8 → 9 → 10 bumps (lancedb 0.31 → 0.33 → 0.37, #312/#371), not from a
retrieval quality loss: Recall@5 was unchanged and 13 of 73 queries shifted
rank, every shift ≤2 positions (`clean-shutdown-inflight-writes` moved 9→7).
A separate 9 of 73 queries changed which chunk ranked top; that is the
top_chunk_pass count below, not the rank-shift count. lance PR #6950
(v9.0.0) rewrote the flat/unindexed KNN top-k heap and changed tie-break
admission — exactly the path small corpora (<256 rows, no ANN index) use.
lancedb query defaults were byte-identical across 0.33–0.37, so no query
knob restores an old ordering. When a lance major bump trips the gate with
this signature (recall stable, small rank shuffles), re-baseline rather than
pin. Research artifact:
`.cheese/research/lancedb-lance9-ranking-regression/`.

The re-baseline also moved `top_chunk_pass` 36→34: it lost protection for
`cli-mcp-same-transport`, `error-variants`, `tracing-target-namespacing`, and
`workspace-root-discovery` (their top chunk regressed but the query still
places the right chunk within top-5, so Recall@5 is unaffected), and gained
it for `index-refresh-on-write` and `outside-root-refused`. A future
re-baseline that drops `top_chunk_pass` further without a matching lance
note is worth a second look.

_Source: PR #314, PR #439 · Updated: 2026-09-01 · Supersedes: —_
