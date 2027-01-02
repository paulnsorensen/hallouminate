# Agent grep control

Use an LLM that can choose and refine grep searches, not a single literal query or a BM25 ranking. Let it list files, inspect context, follow identifiers, discard false leads and stop within budget. [Research: How can Hallouminate benchmark search, steel threads and domain modeling against grep?](sources/benchmark-search-threads-domain-modeling.md) distinguishes the value of the wiki from that of the search tool.

## Matched agent runs

The proposed control and treatment use the same model version, prompt, snapshot, sampling settings, turn and token caps, evidence allowance and timeout. Start each attempt fresh. Hide gold labels, other attempts, prior results and patches. Freeze predictions before scoring. Randomize arm order; retain failures, search transcripts, tokens, latency and cost.

- A: source with list, grep and read.
- B: A plus the frozen wiki, accessible with the same tools.
- C: B plus lexical-only `ground`.
- D: C with dense retrieval enabled and reranking unchanged.

B minus A tests content. C minus B tests the lexical tool. D minus C tests adding embeddings. D minus A mixes all three. For document-only tasks start with B on identical files. Keep one-shot BM25 and fusion as separate diagnostics, not as substitutes for an agent.

## Grading steel threads

A valid steel thread requires the ordered decisions and the visible outcome for one concrete input. Write the entry point, required edges, branch conditions, state change, acceptable alternative paths and evidence spans before the run. Score node and edge precision/recall, order and complete-path success. A missing critical decision or wrong terminal effect fails the scenario even when every file is present.

Example: index identical content in two worktrees, edit one, then remove a page. Trace content reuse separately from membership and verify the sibling still sees its own document. Check `crates/hallouminate-domain/src/common.rs:62-89`, `crates/hallouminate-domain/src/indexer/content_key.rs:43-99` and `crates/hallouminate-adapters/src/lance.rs:2078-2133`. A frozen fixture is not the behavior oracle.

## Grading domain modeling with counterexamples

Domain modeling requires concepts, ownership, typed relationships and enforceable rules. Normalize aliases. Score each rule as condition, obligation or prohibition, consequence and supporting evidence. Test predictions on unseen cases: the same corpus name under a different root, or different bytes under the same path. Penalize unsupported claims and contradictions. Critical rules and counterexample predictions must both pass. Blind graders can resolve valid alternative decompositions.

## Interpreting small differences

Pair outcomes within question, aggregate repeated attempts before bootstrapping questions, and report uncertainty and a repository-weighted view. Stratify by snapshot size, identifier overlap and layers crossed. Add distractors to fixed tasks and check naturally larger repositories separately. See [retrieval benchmark planning](retrieval-benchmark-planning.md).

_Source: research/benchmark-search-threads-domain-modeling/benchmark-search-threads-domain-modeling.md · Updated: 2027-01-01 · Supersedes: —_
