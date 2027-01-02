# Ground retrieval evaluation (#288)

This model-backed integration target measures the production Ground path without
changing the runtime crossencoder default.
For an independent lexical comparison outside this gate, see the
[whole-file BM25 experiment](whole-file.md).

## Corpus and queries

`fixtures/wiki/` is a deliberate frozen corpus. Issue #288 refreshes only the
files needed by the new cases: live `architecture.md` (including the citation
definitions after `## Testing`) and `worktree-corpus-identity.md`. Do not copy
`ground-search-evaluation.md`: it contains the literal eval query and would be a
meta-distractor rather than user knowledge.

`queries.json` labels every query with one exact expected chunk:
`{file, heading_path, line_start}`. Before any model-backed arm starts, the
engine prepares the frozen Markdown through the production handler and production
tokenizer and rejects any label that is not an actual prepared chunk. The set
includes footnote inversion, worktree isolation, paraphrase, and
lexical-distractor cases. Every measured arm records the expected and actual top
identity plus pass/fail.

The set must stay at or above `MIN_LABELLED_QUERIES` (40) labelled queries, so
that a single query is not worth enough of the aggregate to make a change look
significant when it is noise. The corpus carries topically-adjacent distractor
pages on purpose — several pairs cover neighbouring concerns (path safety versus
sandbox roots, idle exit versus arena retention, embedding model versus
crossencoder) so a query has to discriminate rather than pick the only plausible
page. Queries are a deliberate mix: some share wording with their target chunk,
and some are abstract paraphrases that share no distinctive content word with
it, which is what keeps the set able to tell the lexical and semantic signals
apart.

`fixtures/wiki/shop-catalog/` covers pages that keep their title, description and
tags in YAML frontmatter and use H1 headings for sections, as Open Knowledge
Format pages do. The `catalog-*` queries ask for these pages by title, by
description, by tag and by page text. `finance-report.md` and `dashboard-tour.md`
repeat the same words without owning the topic. Keep the words that a title,
description or tag query tests out of the body of its page, or the query passes
without the frontmatter. Two queries share a word with the body and protect less:
`catalog-description-paraphrase` (`shelf`) and `catalog-title-task` (`carrier`).

Give each query at least one content word that occurs in the text of a page it
should find. Search drops stop words such as `the` and one-letter words, so they
do not count. A query whose only ripgrep hits are in frontmatter raises
`ripgrep-unresolved`, and the harness rejects the run.

Authoring order matters. The query set and fixture corpus are frozen and
measured *before* the ranking code they evaluate is changed, so the queries
cannot be shaped, even unconsciously, toward whatever the new implementation
happens to do well.

## Production evaluation arms

The production embedding configuration comes from `EmbeddingsConfig::default()`:
full-precision Snowflake Arctic-S embeddings and the production cache directory.
No evaluation arm changes the runtime default crossencoder.

`just eval` runs exactly one arm:

- `fusion-without-rerank`

It compares Recall@5, MRR, and committed top-chunk assertions with
`eval/baseline.json`. A regression fails the scheduled evaluation.

`just eval-measure` runs exactly two arms:

1. `fusion-without-rerank`;
2. `fusion-with-jina-reranker-v1-turbo-en`.

The Jina arm uses a bounded 5s evaluation-only rerank timeout so a slow valid
inference is measured rather than reported as the production 2s fallback. It
does not change the runtime crossencoder default.

## Diagnostic artifact

`just eval-measure` writes
`.context/issue-288-eval-results.json`. The artifact contains:

- production embedding configuration and requested arm descriptors;
- Recall@5 and MRR for each arm;
- cold model-load time plus warm p50 and p95 latency;
- every query's rank, top chunk, latency, and reranker signal;
- per-query rank and top-chunk changes between the baseline and Jina arms;
- improved, unchanged, and regressed counts;
- timeout, model-load-failure, and other error diagnostics.

Both arms must complete for a successful measurement. A timeout or model-load
failure is recorded in a structurally valid partial artifact before the command
returns nonzero. The measurement never falls back silently and never declares a
winner. It cannot overwrite `eval/baseline.json`.

## Commands

```sh
just eval-measure
just eval-measure-baseline
just eval
```

`just eval-measure-baseline` runs only `fusion-without-rerank` and writes
`.context/eval-baseline-measurement.json` without a comparison. The file has
the shape of `eval/baseline.json`. The eval workflow's `mode=measure` runs this
recipe, because Jina reranks exceed the 5s deadline on the hosted runner.

Run `just eval-measure` locally for the Jina diagnostic. Jina reranks can also
exceed 5s on a local host. Then set a longer deadline for the Jina arm:

```sh
HALLOUMINATE_EVAL_RERANK_TIMEOUT_MS=60000 just eval-measure
```

The override applies only to the Jina arm. The baseline arm keeps the
production rerank timeout.

Both entry points are ignored tests because first use downloads production
embedding and reranker artifacts and the full query sweep is expensive. Ordinary
tests validate the production arm definitions, query labels, percentile helpers,
diagnostic schema, failure persistence policy, baseline comparison, artifact
isolation, and authoring guidance without loading models.