# Research: Benchmark sizes and model calls

Hallouminate’s `/briesearch` report, last verified 2027-01-01, separates benchmark sizes from model calls. All five public scorers can compare saved predictions to labels without a new LLM judgment.
Canonical source: cheese research corpus file `research/benchmark-sizes-and-model-calls/benchmark-sizes-and-model-calls.md` (local, outside git).
URL: none (local-only report). The primary sources below are public.

## How many documents and questions are in FreshStack?

[FreshStack October 2024](https://huggingface.co/datasets/freshstack/corpus-oct-2024) contains 271,842 documents across five topics (258 MB on the dataset card) and [672 filtered test questions](https://huggingface.co/datasets/freshstack/queries-oct-2024/blob/main/README.md). Godot has 25,482 document rows and 99 questions. The number of indexed IDs differs from the row count: four IDs repeat, leaving 25,477 distinct IDs. Follow the [official data loader](https://github.com/fresh-stack/freshstack/blob/a1c8c45bb8e6b0d5ec2b61852977b67207f0c9d4/freshstack/datasets/data_loader.py#L97-L129): the last text wins for a repeated ID. Do not deduplicate identical texts under different IDs. The check used corpus revision `069f66dc` and query revision `023ac3a1`. GPT-4o helped produce the labels. The [evaluator](https://github.com/fresh-stack/freshstack/blob/main/README.md) uses stored judgments, not fresh generation.

## Public inventories and what requires inference

The public benchmark sizes count different units. Repository snapshots, local indexes and model weights are extra.

- [SWE-Explore-Bench](https://huggingface.co/datasets/SWE-Explore-Bench/SWE-Explore-Bench): 848 issues, 203 repositories, 10 languages. Score supplied line ranges; generating them with an agent or model refinement adds inference.
- [RepoReasoner](https://github.com/DeepSoftwareAnalytics/RepoReasoner): 169 chain examples from a 14-repository dataset. Exclude the separate 858 output predictions. Five samples per chain mean 845 predictions per model and condition, not necessarily 845 requests.
- [iTrust](https://github.com/tobhey/finegrained-traceability): 131 use cases, 226 classes and 286 links in the inspected distribution. A lexical ranking needs no model. The reference preprocessing uses spaCy and fastText.

## CORE-Bench download including rewrites

[CORE-Bench data](https://huggingface.co/datasets/zhangfw123/CORE-Bench/tree/main/data) total 32.2 GB including rewrites. [Level 2](https://huggingface.co/datasets/zhangfw123/CORE-Bench/blob/main/README.md) has 5,061 queries and 9,377,120 items across 632 repos; Level 3 has 2,580 queries and 2,609,581 items across 97 repos. Filter candidates to the correct repository snapshot; totals are not the per-query search space.

See [retrieval benchmark planning](../retrieval-benchmark-planning.md) for execution costs.

_Source: research/benchmark-sizes-and-model-calls/benchmark-sizes-and-model-calls.md, local Godot pilot 0.15.1 nightly · Updated: 2027-01-01 · Supersedes: —_
