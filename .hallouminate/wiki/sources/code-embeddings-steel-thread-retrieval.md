# Research: Can embeddings find steel threads and domain models better than grep?

Hallouminate’s `/briesearch` report, last verified 2027-01-01, compares embeddings with grep for finding steel threads. It finds evidence for better localization in some settings, not for recovering an entire behavior or domain model.
Canonical source: cheese research corpus file `research/code-embeddings-steel-thread-retrieval/code-embeddings-steel-thread-retrieval.md` (local, outside git).
URL: none (local-only report). The primary sources below are public.

## RepoPremium and the small coding agents study

The two agent experiments use different tasks and success criteria.

- [Bellam, small coding agents](https://arxiv.org/abs/2610.33958): adding Qwen3 embedding search to grep, list and read improved Qwen3-32B's all-edited-functions hit rate within ten locations by 3.2 percentage points (500 tasks, five seeds, adjusted p = .014). Larger gains with bundled graph tools are not embedding-only effects.
- [Xue et al., RepoPremium v2](https://arxiv.org/html/2611.20455v2), appendix G.3: 13.5% exact edited-file success with a shell versus 14.6% with dense search over 96 tasks. The difference was not significant. Table 3 is a separate 539-query ranking comparison: whole-file BM25 .432, Jina Code .533 and rank fusion .551 nDCG@10. BM25 does not perform a sequence of searches.

## Corpus size and candidate recall

[CORE-Bench, appendix G](https://arxiv.org/pdf/2606.11864) reports Level 2 Recall@100 for focused issues. The numbers below are percentages of relevant chunks, not issues solved.

| Retriever | Small | Large |
| --- | ---: | ---: |
| BM25 | 50.0 | 34.6 |
| Qwen3 0.6B | 54.3 | 45.6 |
| Jina Code 0.5B | 62.1 | 53.1 |
| CodeRankEmbed | 43.7 | 28.8 |

The specialist label does not guarantee a win. Model, training and repository mix vary. A separate [Trino experiment, table 9](https://arxiv.org/pdf/2607.11046) reports 0.11 minutes for raw-source BM25 indexing versus 26.97 for Qwen3 0.6B on 988,722 Java lines. Neither is a local Hallouminate timing.

See [code embedding selection](../code-embedding-selection.md) for model fit and [agent grep control](../agent-grep-control.md) for the missing behavioral comparison.

_Source: research/code-embeddings-steel-thread-retrieval/code-embeddings-steel-thread-retrieval.md · Updated: 2027-01-01 · Supersedes: —_
