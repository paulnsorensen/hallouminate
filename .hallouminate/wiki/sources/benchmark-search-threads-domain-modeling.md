# Research: How can Hallouminate benchmark search, steel threads and domain modeling against grep?

Hallouminate’s `/briesearch` report, last verified 2027-01-01, surveys public answer keys for call chains and domain rules. The closest proxies for steel thread identification and domain modeling cover parts of the task, not the whole thing.
Canonical source: cheese research corpus file `research/benchmark-search-threads-domain-modeling/benchmark-search-threads-domain-modeling.md` (local, outside git).
URL: none (local-only report). The primary sources below are public.

## Which evidence can be graded?

The benchmark survey distinguishes a ranked search hit from a demonstrated behavior:

- [FreshStack](https://github.com/fresh-stack/freshstack/blob/main/README.md) links technical questions to evidence for individual answer facts. Several documents can support one fact.
- [SWE-Explore-Bench](https://github.com/Qiushao-E/SWE-Explore-Bench) grades source line regions derived from successful solutions. Relevant edits need not include every cause or caller.
- [RepoReasoner](https://arxiv.org/html/2607.25996) gives ordered file-chain targets. Set F1 can be high for a reversed chain. Even an exact file sequence omits branch predicates.
- [iTrust](https://github.com/tobhey/finegrained-traceability/tree/main/datasets/iTrust) links use cases to classes. A correct link does not explain when the system must reject a request.

The survey did not establish a ready-made public answer key covering domain ownership, invariants and unseen counterexamples together. That is a limit of this search, not proof of absence.

## What the pilot would isolate

The [proposed agent experiment](https://github.com/paulnsorensen/hallouminate/pull/333) changes access to a whole wiki. Its effect could be content rather than ranking. The [agent grep control](../agent-grep-control.md) holds documents fixed for a search comparison and varies only dense retrieval for an embedding comparison.

The [ground evaluation](../ground-search-evaluation.md) instead joins expected files and exact passages to saved results. The report reviewed `eval/queries.json:1-857` and `eval/baseline.json:1-1662`; it did not rerun the model or grade an agent.

_Source: research/benchmark-search-threads-domain-modeling/benchmark-search-threads-domain-modeling.md · Updated: 2027-01-01 · Supersedes: —_
