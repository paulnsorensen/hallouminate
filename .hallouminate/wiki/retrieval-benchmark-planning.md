# Retrieval benchmark planning

Run saved-label search benchmarks locally without paid model calls. Lexical scoring needs no model but an agent using grep still performs inference. [Research: Benchmark sizes and model calls](sources/benchmark-sizes-and-model-calls.md) separates building the index, predicting, and grading. This is a planning guide, not a measured runtime guarantee.

## Can FreshStack run on a GitHub Actions runner?

FreshStack is a practical first trial: pin both release revisions, start with Godot, preserve document IDs, and score a saved ranking against its nugget labels. Record the query field, cutoff and scorer version. A custom hit rate is not the official leaderboard metric. Keep the [existing wiki evaluation](ground-search-evaluation.md) separate.

Proposed CI split, not an enabled workflow:

- Pull requests: deterministic fixture, label and scorer checks, including a known wrong rank. Use a small pinned lexical sample if fast.
- Manual or weekly: cached FreshStack retrieval with separate cold and warm times. Pin model, tokenizer and dataset versions. Record coverage, timeouts, disk and peak memory. Start report-only; calibrate variance before gating.
- Trusted manual runs: matched [agent grep control](agent-grep-control.md) with explicit spend and time limits. Do not expose model credentials to untrusted changes. Saved rankings can be rescored without another agent run.

## Local Godot indexing time for CI

A full FreshStack Godot index with Snowflake took 90 min 25 s on a Ryzen AI 9 HX 370. The trial used Hallouminate 0.15.1 nightly, one plain-text file per distinct document ID and cached model files. Pin corpus `069f66dc`, queries `023ac3a1` and evaluator `a1c8c45b`. The [dataset inventory](sources/benchmark-sizes-and-model-calls.md) explains the duplicate IDs.

- Lexical-only `ground`: 233.46 s from listening to boot catch-up for 25,477 files, then 129.86 s for 99 serial CLI searches. The foreground index request can report zero changes because startup already indexed the files. Verify the daemon count.
- Independent SQLite FTS5 BM25: about 11 s including local loading, building and searching. This is a machine baseline, not an LLM using grep. The official scorer took about 0.05 s per 99-query ranking.
- On a shared 95-document pool only, boot indexing took 0.78 s lexical versus 34.26 s with full-precision Snowflake. Do not treat a shortlist as a full search test: the union of the first five queries’ twenty best lexical candidates contained no positive evidence at all for two questions.
- Full-precision Snowflake Arctic-S on CPU: 5,425.33 s for all 25,477 documents, measured from daemon listening until the boot catch-up count. This supersedes the initial stopped run. An unchanged strict check after database maintenance took 0.32 s.

### How should CI handle a FreshStack Godot indexing timeout?

The full Godot build outlasted the 900 s `index` client deadline (`crates/hallouminate-daemon/src/client.rs:580-586`), but the daemon continued indexing. A strict check during maintenance also hit its 30 s wait. Wait for the daemon’s boot count and maintenance to finish before checking `index --strict`. A zero-change result alone does not establish the size of the index. Reuse a matching store for query runs rather than rebuilding it for each change.

These are planning observations, not pass thresholds. They exclude downloads, installation and queue time. Benchmark the target runner before setting a timeout.

## Local runtime budget

Estimate wall time as download plus preparation plus indexing plus queries times mean warm search time plus scoring. Measure on the target runner. Cache hits remove work only when the snapshot, representation and model agree. Report queue time and cold load separately. A timeout is not a runtime observation.

- iTrust: score 131 × 226 = 29,606 candidate pairs. At an assumed 1,000 comparisons/s this takes about 30 seconds. This is the smallest link-recovery check.
- SWE-Explore: account for snapshot fetches and per-revision indexes, not only the 848 queries. Cache by revision. At one minute per agent attempt, one pass would take about 14 hours before setup.
- RepoReasoner: grading a supplied chain is cheap compared with generating it. For 169 cases at five attempts and one minute per attempt, allow about 14 hours per arm serially. That minute is an assumption.
- CORE-Bench: shard by snapshot. The full download exceeds the 14 GB disk on a [standard public Linux hosted runner](https://docs.github.com/en/actions/reference/runners/github-hosted-runners). Just one 384-wide float32 vector per Level 2 item would take about 13.4 GiB before index overhead. At a hypothetical 100 items/s, allow 26 hours for Level 2 or 7.25 for Level 3 just to encode.

## Agent cost is a separate budget

A hypothetical 24 scenarios × four arms × ten repetitions means 960 sessions, not 960 model calls. At one minute per session that is 16 serial hours before any judge. Extrapolate from a small matched pilot and report failures rather than silently dropping slow runs.

_Source: research/benchmark-sizes-and-model-calls/benchmark-sizes-and-model-calls.md, local Godot daemon log and strict CLI check 0.15.1 nightly · Updated: 2027-01-01 · Supersedes: incomplete full-index timing · 2027-01-01_
