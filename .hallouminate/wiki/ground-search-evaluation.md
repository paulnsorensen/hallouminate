# Ground search evaluation

The 85-query wiki evaluation measures the expected file rank and exact passage match, not task completion.[^catalog] It tests a frozen corpus rather than the live wiki. [Research: How can Hallouminate benchmark search, steel threads and domain modeling against grep?](sources/benchmark-search-threads-domain-modeling.md) explains why a correct file need not put the best evidence first.

## What the current evaluation measures

At `f0e8b7e7`, the committed baseline includes 12 shop-catalog queries about frontmatter and page text. The expected file ranked in the first five for 82/85 queries (Recall@5 0.9647, MRR 0.7801). It ranked first for 55, but only 44 had the exact expected passage first. Cold load took 2.297 seconds. Warm p50/p95 were 60/117 ms. These are saved measurements, not a fresh run.[^catalog]

## Earlier 73-query baseline

The fixture at `df42db89` has 36 Markdown documents (153,932 bytes). Each query names one exact prepared chunk by file, heading path and starting line. Preparation checks the label before inference. Freeze questions and targets before changing retrieval; do not add this page to the fixtures. See `eval/README.md:8-37`.

The committed results at `80b8764e` (2026-09-10), not a fresh run, give file MRR 0.7510. Joining `eval/baseline.json:1-1662` and `eval/queries.json:1-857` by ID gives:

- 70/73 expected files in the top five, 44/73 first, 26 at ranks two through five, three outside the first five.
- 33/73 exact passages first. The other 11 first-file hits returned a different chunk. A disagreement with a label does not prove the answer was wrong.

### Earlier cold load and warm query time

That 73-query evaluation reports 4.293 seconds for cold model load and 73/77 ms warm p50/p95. The 73 measured query latencies sum to 5.301 seconds. Do not quote their sum with cold load as CI duration: build, daemon startup, indexing and a separate warm-up sweep also take time. See `eval/baseline.json:23-1655` and `crates/hallouminate/tests/eval_ground_recall.rs:822-836`.

## Does eval-measure compare grep?

`qjust eval` checks production fusion with full-precision Snowflake Arctic-S, no crossencoder, against the committed file and passage baseline. `qjust eval-measure-baseline` records the same arm without enforcing it. `qjust eval-measure` compares that arm with Jina v1 turbo reranking locally. It changes neither the encoder nor the runtime default. None tests an agent using grep.

The weekly Monday 07:17 UTC and manual jobs use a 120-minute timeout. Hosted measure mode skips Jina because it exceeds the evaluation deadline. Fixture checks alone need no models. See `justfile:47-58`, `eval/README.md:52-75` and `.github/workflows/eval.yml:3-18,31-38,74-100`.

## How to extend passage scoring

The search experiment should keep the gate unchanged. Save ranked passages, not just the top tuple, for passage Recall@5 and reciprocal rank. Audit disagreements and a sample of matches blind. Count a required fact once even if several passages support it, at a fixed evidence budget.

For example, `eval/queries.json:271-281` labels the deletion guard in `eval/fixtures/wiki/index-incremental-diff.md:41-53`. The frozen `eval/fixtures/wiki/worktree-corpus-identity.md:19-23` also describes the guard. Check current code separately for behavior claims. See [agent grep control](agent-grep-control.md).

## Historical proposal, not the current gate

[Issue 288](https://github.com/paulnsorensen/hallouminate/issues/288) responded to a saturated 16-page, 26-query set (four variants with file Recall@5 of 1.000). It called for paraphrases, lexical distractors, worktree isolation and prose above footnotes. Its old automatic qualification rule required +0.05 MRR for at most 500 ms extra median latency. The historical Jina v2 multilingual result improved .8917 to .9583 but added 3,272 ms. No candidate qualified.

[Search reliability ADR 002](search-reliability-loop-002.md) replaced that selection rule with a production regression gate and a separate diagnostic. The [original design](ground-search-quality.md) and [production-readiness research](https://github.com/paulnsorensen/hallouminate/issues/288#issuecomment-5067056188) give the history, not new release criteria.

_Source: eval/README.md, baseline at 80b8764e, issue 288 and benchmark survey, saved timing audit · Updated: 2027-01-02 · Supersedes: 2026-07-24 draft describing the 26-query harness and proposed qualification matrix as current_

[^catalog]: `eval/README.md:33-40` and `eval/baseline.json:19-1917` at `f0e8b7e7`. Count `catalog-` IDs, file ranks and exact `expected_top` / `actual_top` matches in `measurements[0].queries`.
