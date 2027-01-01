---
status: reviewed
last_verified: 2026-08-09
confidence: high
sources:
  - .cheese/specs/ground-signal-fusion.md
  - .cheese/notes/ground-ranking-fusion-audit.md
  - https://github.com/paulnsorensen/hallouminate/pull/290
---
# Ground signal fusion ADRs

Ranked ground combines four retrieval signals with bounded heading and authored-content signals. Phrase search remains separate, and generated navigation stays searchable.[^structure]

ADR-001 through ADR-007 preserve the earlier fusion decisions. ADR-008 records the structural ranking added in PR #575. ADR-009 adds exact matches to the candidate pool. ADR-010 counts the frontmatter title as a page title.

**This page is the durable record, not a companion to one.** The implementation contract it was written against, `.cheese/specs/ground-signal-fusion.md`, lives under the gitignored `.cheese/` tree and is not in the repository — a future reader has these ADRs and the code, nothing else. Cite the code seams, not the spec.

The decisions shipped. Verified against the tree at 2026-08-09: `WeightedRRFReranker` is gone, weighted N-list RRF lives in `crates/hallouminate-domain/src/search/fuse.rs`, and the four signal weights ADR-006 argues about are live constants — `FTS_WEIGHT = 2.0`, `VECTOR_WEIGHT = 1.0`, `RIPGREP_WEIGHT = 0.5`, `CONTAINS_WEIGHT = 0.5` in `crates/hallouminate-domain/src/search.rs`. `fuse` breaks score ties toward the chunk more signals agreed on, then by `chunk_id` for determinism, and a chunk repeated within one list contributes only from its best rank.

### ADR-001: Move N-signal fusion into the domain layer [status: accepted]

- **Context:** Ground has four retrieval signals. BM25 and dense vector fuse inside LanceDB via a weighted RRF reranker; ripgrep and FM-Index `contains()` are applied afterwards as additive score bonuses. RRF is rank-based precisely because raw retriever scores are incommensurable, so an additive bonus is not on the same scale as a fused RRF score. Measured consequence: the full fused score range across a 50-candidate pool is 0.0225, while the two bonuses total 0.0333, enough for one literal substring hit to lift the worst-ranked chunk above the best-ranked one. The obvious fix, adding the extra signals as further ranked lists inside LanceDB's reranker, is unavailable: the `lancedb` 0.31 Rust crate's `Reranker` trait exposes only `rerank_hybrid(vector, fts)`, exactly two lists. The multi-list RRF API found during research is Python-SDK only.
- **Decision:** LanceDB becomes a retrieval backend returning per-signal ranked lists unfused. `hallouminate-domain::search` owns a single weighted RRF stage over all four signals as peers. `WeightedRRFReranker` retires.
- **Alternatives:** A second-level RRF treating LanceDB's fused output as one list, rejected because FTS and vector would pass through RRF twice and their effective weighting becomes hard to reason about. Making the bonuses rank-proportional and scaled to the fused range, rejected because it fixes the arithmetic while keeping a layering split that does not match the documented vendor pattern of signals-as-ranked-lists.
- **Consequences:** Ranking becomes our code, which is the point, but any optimisation inside LanceDB's `rerank_hybrid` is lost and retrieving two lists separately may cost more than one fused query. It also opens the door to adding further signals cheaply.

### ADR-002: Rank the literal signals by distinct-term match count [status: accepted]

- **Context:** RRF consumes ranked lists. The FM-Index `contains()` pass returns an unordered set with no intrinsic rank, and ripgrep returns hits with no relevance ordering. Converting these into ranked lists needs a quantity to sort by, and neither signal produces a score.
- **Decision:** Order both literal signals by the number of distinct query terms a chunk matched, descending. This is only possible once matching is per-term, which couples this decision to ADR-004.
- **Alternatives:** Ranking by raw match count, rejected because a chunk repeating one term would outrank a chunk covering several. Leaving the signals unranked and giving every member the same RRF rank, rejected because it reintroduces the flat-contribution problem this work exists to remove.
- **Consequences:** The per-term pass becomes required rather than optional, since without it there is no rank key. This is an agent-inferred ranking semantic rather than a user-chosen one, recorded as such in the spec's `agent_introduced_scope`, and is the most revisable decision in the set.

### ADR-003: Resolve ripgrep hits to chunk granularity [status: accepted]

- **Context:** Ripgrep currently fuses at file level. The code comments that rg "has no notion of our chunk_id scheme", but `RipgrepHit` carries `line: u64` from rg's JSON output and chunks carry `line_start` and `line_end`, so the mapping is arithmetic. The file-level restriction is a design choice, not a limitation.
- **Decision:** Map each hit's line into the chunk whose line range contains it, producing a chunk-level ranked list. Hits falling outside every chunk range are dropped.
- **Alternatives:** Keeping file-level fusion, rejected because a file-level rank boosts every chunk in that file equally, including irrelevant ones, and because it leaves ripgrep the only signal ranking at a different grain than the other three.
- **Consequences:** All four signals rank at chunk grain, which is what makes them true peers in fusion. The drop rule needs verification: if most hits land in footnote regions or stripped content, the signal could silently lose most of its matches.

### ADR-004: Whitespace and punctuation term splitting with stopword removal [status: accepted]

- **Context:** Both literal signals receive the entire raw query string. Ripgrep runs `--fixed-strings` against the whole query and the FM-Index runs `contains(search_text, '<whole query>')`, so a multi-word natural-language question can never match. Confirmed empirically: running rg with the code's own flags over all twelve eval queries returned zero matching files for every query. The embedding tokenizer at `corpus/chunker.rs:111-115` is a subword tokenizer and would produce word pieces, not terms, so it cannot be reused.
- **Decision:** A dependency-free splitter in the domain layer: lowercase, split on whitespace and punctuation, drop a small English stopword list.
- **Alternatives:** Mirroring LanceDB's default FTS analyzer exactly, rejected for now because that analyzer's behaviour is unknown and may not be introspectable from Rust, though it would be more coherent. A content-word heuristic keeping only discriminative tokens, rejected as premature tuning surface before the eval can measure it.
- **Consequences:** The lexical signals and the FTS signal will disagree about what a term is. Accepted knowingly; the expanded eval is the instrument for deciding whether it matters.

### ADR-005: Author the expanded eval set before implementing [status: accepted]

- **Context:** PR #290 replaced the benchmark in the same commit as the ranking code, leaving its accuracy claim unmeasured rather than disproven. The current twelve-query set cannot distinguish a real gain from noise, since one query is 8.3 points of Recall@5 and the set already sits at 11/12. The fixture corpus and query set were also authored together in #290 by the same process, which makes the current 9/12 rank-1 result a ceiling estimate rather than a neutral one.
- **Decision:** Expand the query set to roughly 40 labelled queries and the fixture corpus to roughly 35 files, including abstract paraphrases with no lexical overlap and topically-adjacent distractor documents. Author and freeze all of it against unmodified `main`, and measure a baseline, before any ranking code in the spec is written.
- **Alternatives:** Shipping the ranking changes unmeasured and documenting that honestly, rejected by the user in favour of measurement. No-regression testing against the existing twelve queries plus fusion unit tests, rejected as unable to detect whether the change helped, only whether it broke something.
- **Consequences:** The committed `eval/baseline.json` is invalidated by design and must be hand-regenerated after human review, since no code path writes it. The work gains a sequencing constraint: eval first, code second. This is the decision that prevents repeating #290's pattern.

### ADR-006: Keep the shipped 0.5/0.5 literal weights and amend criterion 2 rather than restore 1.0/1.0 [status: accepted]

- **Context:** Acceptance criterion 2 (`.cheese/specs/ground-signal-fusion.md:103`) requires that a chunk ranked first by a single signal never outrank a chunk ranked first by two or more signals. The invariant holds only when `max_weight <= sum of the two smallest weights`. At the shipped weights (FTS 2.0, vector 1.0, ripgrep 0.5, FM 0.5), `2.0 > 0.5 + 0.5`, so the criterion is violated. At `k=60` and a 50-candidate pool, the tightest realizable configuration (one chunk first by FTS alone, last elsewhere; another first by ripgrep and FM together, last elsewhere) scores the single-signal chunk **+7.4924e-03** above the two-signal chunk under the shipped weights — a real inversion, not a rounding artifact. The `fuse.rs` invariant test's own (non-tightest) configuration shows the same violation at −3.704e-03. Restoring `w_rg`/`w_fm` to the spec's originally planned 1.0/1.0 would satisfy the invariant — at that weighting the tightest configuration is an **exact tie** (0.0000e+00), not a pass with margin, and the test's own configuration holds at +8.50e-05 — but the expanded 73-query eval set measured the 1.0/1.0 arm as a 0.0137 Recall@5 regression against 0.5/0.5, which the user weighed and rejected.
- **Decision:** Keep the shipped weights (FTS 2.0 / vector 1.0 / ripgrep 0.5 / FM 0.5). Amend acceptance criterion 2 into its weight-conditional form — the invariant holds only when `max_weight <= sum of the two smallest weights`, and is incompatible with any dominant signal weight — rather than restoring 1.0/1.0 to satisfy the criterion as originally worded.
- **Alternatives:** Restoring `w_rg`/`w_fm` to 1.0 to make the shipped build conform to criterion 2 as originally worded, rejected because it costs the measured 0.0137 Recall@5 regression for a criterion that, even satisfied, offers zero margin at its own tightest configuration. Leaving the criterion unresolved and unstated, rejected because that ships a violated acceptance criterion with nothing in the tree recording it.
- **Consequences:** Criterion 2's original wording assumed roughly equal signal weights and cannot coexist with a dominant signal weight under any RRF weighting scheme — this is a general property of weighted RRF, not specific to this implementation. Future weight changes must re-check `max_weight <= sum of the two smallest weights` before assuming the invariant holds; the `fuse.rs` test now asserts against the live `search::*` weight constants rather than a hardcoded configuration, so a future weight change that breaks the invariant fails the test instead of passing silently.

### ADR-007: Literal signals are scoped to the FTS/vector candidate pool [status: accepted, amended by ADR-009]

- **Context:** `search_with_ripgrep` (`crates/hallouminate-domain/src/search.rs:77`) computes both literal signals over `signals.hits`, the map `store.retrieve_signals` populates from BM25 FTS and the vector search (`search.rs:88`, `search.rs:92`). `resolve_rg_hits_to_chunks(&signals.hits, &rg_hits)` (`search.rs:121`) filters ripgrep hits to chunks already present in that map, and `contains_term_counts(&signals.hits, &terms)` (`search.rs:146`) iterates the same map. Neither literal signal can therefore surface a chunk the FTS/vector pool did not already retrieve — they reorder the pool, not extend it. This is not a regression from `main`: the pre-existing `apply_rg_boost` was likewise applied in place over already-retrieved hits. It matters because `ripgrep.rs:3-6` describes the ripgrep signal as covering "the gap LanceDB's BM25 tokenizer misses: identifiers with embedded punctuation and raw substrings inside code fences" — precisely the chunks FTS may fail to retrieve. If such a chunk falls outside the FTS/vector top-`limit` pool, both literal signals return empty for it, and the gap the ripgrep signal exists to cover is not covered when it falls outside that pool.
- **Decision:** Keep the pool-gating as shipped and document the constraint rather than fix it now. `search.rs`'s module doc and `search_with_ripgrep`'s doc comment, and `ripgrep.rs`'s module doc, now state that the two literal signals are scoped to the FTS/vector pool and reorder rather than contribute candidates.
- **Alternatives:** Making the literal signals peer retrieval paths, rejected for this pass because it requires two new retrieval paths, not one round trip, and would change ranking output. Resolving a ripgrep `(file, line)` hit to a chunk id independent of the pool requires a store lookup by `(file_ref, line)` containment — chunk line ranges are only known for chunks already retrieved — which is a new query shape, not a resolve-in-place function. The FM signal would need a corpus-wide `contains()` scan rather than a scan over the pooled `search_text`, which is also a new retrieval path. Both changes would move ranking output and therefore invalidate the hand-committed `eval/baseline.json`, which ADR-005 requires be regenerated only after human review — an unreviewed baseline invalidation is not acceptable inside a documentation-accuracy fix.
- **Consequences:** The pool constraint stands as shipped behavior, now documented rather than overstated. A chunk that only the ripgrep or FM-Index signal would find, and that lies outside the FTS/vector top-`limit` pool, is not retrieved. Making the two literal signals true independent retrieval paths — the union case ADR-001 gestures at when it says peers — is filed as follow-up work, not fixed here.

### ADR-008: Add bounded heading and authored-content evidence [status: accepted]

Structural ranking gives relevant H1 titles stronger evidence than lower headings, while keeping generated index navigation available for retrieval and drift diagnosis.[^structure]

- **Decision:** Add ranked RRF lists for H1 evidence (0.5), lower-heading evidence (0.35), and authored or unclassified content (0.35). Preserve the four retrieval weights.
- **Matching:** Count distinct query terms in parsed headings. Require meaningful overlap rather than one incidental shared word. Repeated terms do not add evidence.
- **Ordering:** Use the original four-signal order to break structural ties. Fuse the original lists with the structural lists; do not count the baseline twice.
- **Section evidence:** Add lower-heading evidence only when its query coverage exceeds the document title's coverage. H1 evidence is bounded, not unconditional title precedence.
- **Navigation:** Classify parsed generated-marker spans, not filenames or link counts. Mixed indexes retain normal relevance for authored prose. Generated navigation remains eligible.
- **Split files:** Classify heading-only chunks in generated-only documents as navigation. This prevents a title chunk from defeating navigation weighting during maximum-chunk file rollup.
- **Boundaries:** Apply structural signals before optional crossencoder reranking and file rollup. They reorder existing candidates and cannot recover missing candidates.
- **Phrase search:** Keep literal phrase matching and occurrence-count ordering unchanged. Structural weights apply only to ranked search.
- **Validation:** Keep the existing 73-query evaluation unchanged. Separate synthetic fixtures cover titles, nearby leads, H2 answers, mixed indexes, and split navigation.[^structure]

See [Domain model](domain-model.md) for the stored metadata and schema-rebuild contract.

### ADR-009: Let exact matches add candidates, and give ripgrep a second pass [status: accepted]

A chunk that holds the query exactly now enters the candidate pool itself, and ripgrep reads the pool files when its root pass spent its hits elsewhere. This amends ADR-007: ripgrep and `contains()` still only rank the pool.[^exact]

- **Context:** Two defects hid exact matches in a large repository. BM25 splits `queue-depth` into words, so the page that holds the identifier can miss the pool. The root ripgrep pass stops at `limit` hits in path order, so the files that sort first used up the budget. In a private 60-query set on a monorepo, ground discarded every ripgrep hit in 55 queries.
- **Exact match:** An identifier must occur in the chunk body. The scan checks rows with footnote markers after it removes footnotes. A repeated summary or a footnote definition alone cannot use up the match limit. The heading scan returns at most 500 candidates and allows different separators, so `queue drain` can find `Queue-drain` even when BM25 and vector search miss it. Ground checks the heading words before it ranks the chunk. The heading scan reads the parsed `structure` column, so it covers every Markdown heading form and no example inside a code block. A partial match has weight 1.0. A page whose title equals the topic gets one more list of weight 6.5, which exceeds the sum of the weights that are not exact evidence. A match of the whole query, or a glossary entry for its topic, gets two such lists, so the best one ranks before every title. A part of the query that matches more than `limit` chunks is ignored.
- **Second ripgrep pass:** Ground reads the pool files when no root hit resolves, or when the root pass was cut and more than half of its hits lie outside the pool. Equal term counts of that pass settle by BM25 score, not by path. The counts themselves do not change, because fusion compares them across corpora. When the second pass fails, ground warns and keeps the matches of the root pass.
- **File name:** A page whose name holds only query terms gets weight 0.5. A name of one word counts only for queries of at most three terms.
- **Shared files:** Identical copies of a chunk rank once and return once per corpus. A path and chunk ordinal can refer to different revisions when roots index at different times. If the text, search text, structure, or line range differs, fusion keeps the scores separate without changing the public chunk ID.
- **Alternatives:** Reading the pool files for every query was measured and rejected. It failed the 73-query evaluation, because broad ripgrep coverage in path order moved top chunks. Giving equal counts one shared rank and spreading the pool over more files failed the evaluation too.
- **Consequences:** The evaluation passes with the committed baseline: two more queries pass on the top chunk, and one expected file moves from rank 8 to 9. The root ripgrep pass still cannot add a candidate, so issue #295 stays open for text that is not an identifier or a heading.

### ADR-010: Count the frontmatter title as a page title beside the H1 [status: accepted]

Ranked ground accepts either the frontmatter `title` or the first H1 as the page title, for the title evidence of ADR-008 and the exact match of ADR-009.[^frontmatter-title]

- **Context:** Open Knowledge Format (OKF) pages and many documentation sites keep the page title in YAML frontmatter and use H1 headings for sections. Indexing dropped that title. A search for a concept of the official OKF sample bundles by its own title ranked it first for 31 of 53 concepts.[^okf]
- **Decision:** Keep both titles. The one that covers more query terms counts once, with the H1 weight of ADR-008. The frontmatter title and description also build the page summary, and the leading tags that fit in 120 characters join `search_text`. The three keys are read apart from the lifecycle keys, so a block that holds one of them twice loses only these three.
- **Match limit:** Every chunk of a page carries the frontmatter title, so the exact scan keeps one chunk of a page for it: authored text before generated navigation, then a chunk with an equal heading, then the first chunk. Otherwise a page with many chunks could use up the limit. The scan itself still reads at most 500 chunks.
- **Scan limits:** The heading scan of ADR-009 applies unchanged. The title must equal a topic of at most eight words, apart from punctuation at its end. The topic leaves out the function words around the query, so `How to rotate the falcon`, with the topic `rotate the falcon`, does not find its own title in the scan. Neither does a title that starts with punctuation, such as a quote mark. BM25 usually finds these pages, because the title is in `search_text`.
- **Storage:** The title is an optional `frontmatter_title` key in the `structure` JSON. The store schema version stays 7, and the content key of a row without the title does not change. Pages in an index that already exists get the new fields when they change.
- **Alternatives:** Replacing the H1 title with the frontmatter title was built and rejected. A page with the title `Kestrel rotation | Acme Docs` and the H1 `Kestrel rotation` then lost its exact match for the H1. Raising the schema version was rejected, because every store would rebuild.
- **Consequences:** In the same sample, the title ranks 53 of 53 concepts first, the description 32 of 53 (was 16), and a body sentence 41 of 51 (was 40). Four of the sample queries moved down one place. The `catalog-*` queries of `eval/queries.json` protect the title, description and tag matches in `just eval`.

### Ripgrep resolution diagnostics

Ground emits `ripgrep-unresolved` only when the candidate pool and ripgrep hits are nonempty, no hits resolve to chunks after the second pass of ADR-009, and at least one hit is outside page frontmatter.
This warning reports hits dropped because their path is outside the retrieved candidate pool.
It separately reports hits whose line falls outside that path's retrieved chunk ranges.
The warning also states whether ripgrep output is truncated.
These diagnostics reuse resolver counters; they do not add candidates or change the literal-signal weights.[^diagnostics]

Ripgrep reads the whole file, but no chunk holds the frontmatter lines, because indexing reads them as page fields. A query that matches only a `title`, a `description` or a tag therefore resolves no ripgrep hit. Nothing is lost, because ADR-010 puts these fields in `search_text`, so ground does not warn. Hits on other keys, such as `owner`, do not warn either, because search leaves these keys out on purpose. To decide this, ground reads the header of each file with a hit, and only when it would otherwise warn. It also checks the hits of the root pass, because the second pass does not read files outside the pool. Ground still warns when it cannot read a file, when the format is not Markdown, when a header does not parse or does not end within 64 KiB, and when the check takes longer than one second.[^frontmatter-hits]

[^exact]: `crates/hallouminate-domain/src/search/exact.rs:30,103-202`; `crates/hallouminate-adapters/src/lance.rs:728-779,3141-3178`; `crates/hallouminate-domain/src/search.rs:608-662` (`fuse_together`), `gather_signals` and `named_files`.
[^diagnostics]: crates/hallouminate-domain/src/search.rs::gather_signals; crates/hallouminate-domain/src/search/ripgrep.rs
[^frontmatter-hits]: `crates/hallouminate-domain/src/search.rs` (`all_in_frontmatter`; tests `hits_only_in_frontmatter_do_not_warn` and `a_lost_hit_outside_frontmatter_still_warns`).
[^frontmatter-title]: `crates/hallouminate-domain/src/indexer/chunk.rs` (`ChunkStructure::titles`); `crates/hallouminate-domain/src/search/exact.rs` (`rate`, `equal_headings`); `crates/hallouminate-domain/src/indexer/format.rs` (`describe_page`); `crates/hallouminate-domain/src/indexer/content_key.rs` (`put_structure`).
[^okf]: [OKF specification v0.3](https://github.com/open-knowledge-format/open-knowledge-format/blob/main/SPEC.md); sample run on its four bundles, unchanged, on 2027-01-01, with one store and daemon for each build.

_Source: PR #561 diagnostics · Updated: 2027-01-01 · Supersedes: the `ripgrep-unresolved` warning for hits that are only in frontmatter_

_Source: ranking audit session 2026-07-25 · Spec: .cheese/specs/ground-signal-fusion.md · Supersedes: —_

[^structure]: [PR #575](https://github.com/paulnsorensen/hallouminate/pull/575); `crates/hallouminate-domain/src/search.rs:234-354`; `crates/hallouminate-domain/src/indexer/format.rs:46-181`; `eval/ranked-heading-relevance-573.json`.

_Source: landed PR #575 · Updated: 2026-10-04 · Supersedes: the four-retrieval-signal-only ranking description; original retrieval weights remain unchanged._
