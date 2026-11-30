# Search reliability loop ADR 004

## ADR-004: Identify wiki-ingest source pages by key, and measure title findability  [status: accepted]

ADR-004 changes how the `wiki-ingest` skill finds the `sources/<slug>.md` page for one external source. It supersedes the source-title part of [ADR-001](search-reliability-loop-001.md). The topic-identity probe and its rollback stay as ADR-001 records them.

- **Context:** ADR-001 made the source-title probe a write gate. The new source page had to rank first for its exact title, or the skill rolled back and returned `blocked`. A generic title cannot pass that gate. In the cheez-wiki corpus on 2026-11-30, 5 to 6 of 347 source pages missed rank 1. The page titled "Pricing" ranked 7. The old dedup also reused a page on a title match alone. So two different sources titled "Pricing" could merge into one page.
- **Decision:** Source-page identity is a direct key lookup with no ranking. The bundled `ingest-ledger source-key` command reads the `sources/` directory on disk (`plugins/hallouminate/skills/wiki-ingest/ingest_ledger.py`). It matches the URL on each page's `Canonical source:` line, or the slug when the source has no URL. It returns `missing`, `unique`, or `clash`. The skill runs it before a write to decide reuse. It runs it again after the write to confirm the identity of a URL source. A failed check rolls back a closed set of claims. The set starts with the claims that wrote or link that source page. It grows to every claim that wrote a page the set restores or deletes. This scope is wider than the spec's AC-7, which named only the claim that wrote the page. A title-only search match is a page to read, never a reuse.
- **Decision:** A source-title probe miss is a warning, never a rollback. The skill returns `written-with-retrieval-warning` and journals a `retrieval-warning` row. The `ingest-ledger title-rank` helper reads a saved `ground` JSON response. It reports the rank of the expected page by file score.
- **Decision:** Source-title findability becomes a periodic measure. Phase 5 runs after each ingest that writes or reuses a source page. It runs every source-page H1 through `hallouminate ground` and `title-rank`. It reports each miss and changes no page. It appends one `findability-measure` row with the rank-1 count.
- **Alternatives:** Agent judgment over search results was rejected, because the owner chose a deterministic check. The rank-1 gate for source titles was rejected, because a correct page with a generic title can never pass it. A match on any URL in the page body was rejected, because a topic page that cites the URL would then claim the source.
- **Consequences:** Identity no longer depends on the index or the daemon. URLs compare after light normalization: lowercase scheme and host, no fragment, and no single trailing `/` on the path. `http` and `https` stay different. A `Canonical source:` line in another format reads as having no URL. When the launcher cannot run, the skill uses a phrase search for the URL and reads each hit's canonical line. The policy test `wiki_authoring_guidance_has_context_and_retrieval_policy` in `crates/hallouminate/tests/eval_ground_recall.rs` pins the new rules. It also rejects the retired source-title gate.

## Evidence from other corpus tools

Other corpus tools key source identity on a stable identifier, not on search rank. Research on 2026-11-30 checked four tools. Zotero finds duplicates by DOI, ISBN, and title fields.[^zotero] LlamaIndex dedupes documents by document id and content hash.[^llamaindex] LangChain's indexing API records a hash of each document.[^langchain] Better BibTeX gives each item a stable citation key.[^bbt] None of them gates a write on search rank. This research is the basis of the ADR-004 key-lookup decision.

[^zotero]: https://www.zotero.org/support/duplicate_detection
[^llamaindex]: https://developers.llamaindex.ai/python/framework/module_guides/loading/ingestion_pipeline/
[^langchain]: https://python.langchain.com/docs/how_to/indexing/
[^bbt]: https://retorque.re/zotero-better-bibtex/citing/

_Source: wiki-ingest-source-identity spec and owner decision of 2026-11-30 · Updated: 2026-11-30 · Supersedes: the source-title consequence of ADR-001_
