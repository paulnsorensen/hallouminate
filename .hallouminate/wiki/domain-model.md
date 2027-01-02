---
status: stable
last_verified: 2026-08-09
confidence: high
sources:
  - https://github.com/paulnsorensen/hallouminate/issues/288
  - https://github.com/paulnsorensen/hallouminate/pull/290
  - https://github.com/paulnsorensen/hallouminate/pull/320
---
# Domain model

The domain model separates display text, retrieval text, parsed chunk structure, and root-scoped corpus identity. Schema 5 persists optional Markdown structure.[^structure]

PR #290 introduces `search_text`, `CorpusKey`, and older-schema rebuilds in schema 4. PR #575 adds structure metadata and advances the schema to 5.[^spec][^structure]

## Status matrix

| Concern | Prior baseline | Current behavior |
|---|---|---|
| Search/display text | Prepared display `text` feeds rendering and search; claim comments are stripped, footnotes retained | Preserve display behavior; add search-only `search_text` |
| Corpus identity | Bare name with paths carried separately | Pair name with canonical root |
| Delete scope | #215 restricts deletion to active roots | Keep safety; apply pair identity everywhere |
| Search scope | Sibling-worktree rows may coexist | Read only the requesting root |
| Schema mismatch | Older schema fails stale | `< 5` rebuilds; `> 5` remains fatal |
| Source of truth | Filesystem Markdown | Unchanged; Lance remains derived |[^spec][^filesystem]

## Display `text`

`text` is the prepared chunk representation returned in search hits and rendered snippets. It is not byte-for-byte raw Markdown today: indexing removes inline claim-provenance comments before storing the chunk while retaining user-facing prose and footnotes.[^claims]

Issue #288's “verbatim `text`” requirement is therefore interpreted as **unchanged display behavior relative to today**, especially unchanged footnote rendering. A broader change to retain internal claim comments would require an explicit claim-provenance contract decision and is not implied by this draft.

## `search_text`

`search_text` is a deterministic, index-only representation:

```text
heading breadcrumb + "\n" + file summary + "\n" + footnote-stripped display body
```

For a Markdown page with frontmatter `tags`, the leading tags that fit in 120 characters follow the file summary on the same line. The frontmatter `title` and `description` replace the first H1 and the first paragraph in the summary.[^page-fields]

It is added to `PreparedChunk` and the Lance chunks table. Embedding, FTS BM25, and FM exact-substring indexes consume it; snippets, rendering, line evidence, and every footnote mode continue to consume display `text`.[^spec]

Source bindings are `PreparedChunk` (`crates/hallouminate-domain/src/indexer/chunk.rs:9-20`), `PreparedFile.summary` (`chunk.rs:27-40`), and footnote exclusion in `crates/hallouminate-domain/src/footnotes.rs:14-22,82-88`.

### Invariants

- `text` is source-facing evidence; `search_text` is never rendered as source.
- `search_text` is reproducible and disposable with the index.
- Footnote definitions may remain in `text` while absent from search input.
- Breadcrumb and summary ordering is deterministic.
- Index preparation never rewrites Markdown.

LLM-generated context is excluded; #284 may layer it on later while deterministic context remains the credential-free floor.[^f001]

### Size limit

The whole `search_text` must fit the 512-token window of the embedding model, because the tokenizer cuts a longer input and reports nothing. Two limits hold this: at most 384 tokens of body, and at most 504 tokens of breadcrumb, summary, tags and body together. The chunker measures the longest prefix of a page first. When that prefix leaves less than 384 tokens, the page gets a smaller body limit, but never a limit below 96 tokens.[^chunk-limits] The limit applies to the whole page, so one very long heading makes every chunk of that page smaller.

Do not size the window from the body limit alone. From #505 until this rule, the window was 416 tokens, which is the body limit plus 32. In one live store of 41,420 chunks, 25% were longer than that, and the end of each one was missing from its vector. Full-text search was not affected.

Spreadsheet rows are never split, so a very long row can still be cut. A breadcrumb and summary of more than 408 tokens can also exceed the window.

## Parsed chunk structure

`ChunkStructure` carries parsed Markdown document structure through `PreparedChunk` and `SearchHit`. Lance stores it as optional JSON in a nullable UTF-8 `structure` column.[^structure]

- `title` contains the first nonempty parsed H1, if present. The parser does not invent a title from the filename.
- `frontmatter_title` contains the frontmatter `title`, if present. The stored JSON omits the key when it is absent, so adding it needed no schema version. Ranking treats it and `title` as equal page titles; see ADR-010 in [ground signal fusion](ground-signal-fusion-adrs.md).[^page-fields]
- `headings` contains active parsed heading levels and text. Levels remain distinct from the existing display breadcrumb.
- `generated_navigation` identifies generated-marker content, including heading-only chunks in generated-only documents.
- Non-Markdown formats use `None`. Authored index prose keeps normal per-chunk treatment; the filename alone does not classify navigation.

Malformed stored structure JSON produces a warning and `None`; it does not discard search hits. Valid structure remains intact, and SQL null stays neutral.
The warning includes only the error category, line, and column. It excludes payload values. Missing required schema columns still fail.[^structure]

This metadata supports [bounded structural ranking](ground-signal-fusion-adrs.md). It does not change display text, retrieval text, phrase semantics, or the public response shape.[^structure]

## `CorpusKey`

The semantic identity, shipped in #290 at `crates/hallouminate-domain/src/common.rs:45`, is:

```rust
struct CorpusKey {
    name: String,
    canonical_root: PathBuf,
}
```

Root resolution uses `canonicalize_or_passthrough(expand_tilde(configured_root))` consistently across scanning, planning, writes, and queries.[^spec]

### Propagation

The pair replaces bare-name identity through `ChunkStore`, including list, hybrid/lexical search, stats, touch, delete, and prepared-file writes. Lance rows gain UTF-8 `root`; predicates match `corpus = ? AND root = ?`, with `file_ref` identifying a file inside that scope.[^spec]

A repository-derived request resolves the requesting worktree and excludes siblings. A deliberately configured multi-root corpus unions root-scoped searches, while each hit retains its internal corpus/root provenance. This proposal does not by itself add a new public root field to MCP responses.

The current walker returns only `(FileRef, Mtime)` and planning deduplicates by `FileRef`, so implementation must carry owning root out of scan/plan. Overlapping configured roots need one deterministic ownership rule before coding.[^root-carriage]

### Invariants

- Same name plus different root means different identity.
- One worktree cannot list, search, touch, delete, replace, or count another's rows merely because names match.
- Root canonicalization policy is identical at every seam.
- Isolation does not clean retired roots; retired-root garbage collection shipped separately in #304 (`distinct_roots` / `delete_root`), tracked by #286.[^f003]

## Schema-version semantics

`Meta.schema_version` records the derived-store format. Version 5 adds nullable chunk-structure JSON to the existing `search_text`, `root`, and search indexes.[^structure]

| Stored version | Required open behavior |
|---|---|
| `< 5` | Log, recreate the derived table, then run existing catch-up indexing |
| `= 5` | Open normally |
| `> 5` | Fail with the existing fatal newer-schema error |

### Migration invariants

- Supported older schemas require no manual command.
- Rebuild progress/failure is logged; source Markdown is untouched.
- Search cannot treat a partial rebuild as complete.
- Newer schemas are never downgraded or opened optimistically.
- Catch-up regenerates embedding, FTS, and FM from `search_text`.[^spec]

## Bound existing entities

- Footnote block: existing `extract_footnotes` / `FootnoteMode`; only search input changes.
- File summary: existing `PreparedFile.summary`; proposed as document context on each chunk.
- Eval harness: existing `ground_recall_and_mrr_across_variants`; labels gain heading-prefix expectations and latency.
- Crossencoder config: existing `SearchConfig.crossencoder`; the default remains `None`, while `just eval-measure` compares the production baseline with the documented Jina-v1 opt-in without selecting a winner.[^loop]

## Approved follow-on search reliability terms

The approved `search-reliability-loop` spec adds four proposed terms without claiming they are shipped:

- **Source page** — a corpus-local evidence page whose indexed lead contains exact source identity and whose flexible body records supported claims, project relevance, and limitations.
- **Retrieval probe** — a query frozen before drafting and rerun after a write to verify exact page identity or natural discoverability.
- **Production baseline** — the scheduled fusion/no-crossencoder measurement derived from production embedding defaults.
- **Reranker diagnostic** — an explicit two-arm comparison between the production baseline and Jina v1 that reports evidence without selecting a winner.

The same approved design extends `SearchHit` with stored `search_text`, feeds that representation to the crossencoder, and continues building public Ground snippets from display `text`. This aligns every ranking stage on retrieval text without changing the Ground wire response.[^loop]

## Daemon identity and ownership

<certain> These terms define the canonical-daemon design, **shipped in PR #320** (issues #277, #318, #319). The ADRs behind them are [daemon-canonical-identity-001](daemon-canonical-identity-001.md), [-002](daemon-canonical-identity-002.md), and [-003](daemon-canonical-identity-003.md).

**Canonical daemon socket** — The sole environment-independent default transport address for one OS user.
_Avoid_: primary socket, fallback socket
_Code_: `daemon_socket_path`, `canonical_socket_path`; `crates/hallouminate-daemon/src/socket.rs:11-23,48-53`

**Store lock owner** — The process whose open file description holds the exclusive `flock`; PID, socket, and version metadata only describe that holder.
_Avoid_: lock metadata owner
_Code_: `StoreLockOwner`; `crates/hallouminate-adapters/src/lance.rs:38-61,742-764`



## Worktree-index-provisioning terms

<certain> These terms come from the approved `worktree-index-provisioning` spec (issue #427, parts 1 and 3; 2026-08-30). PR #430 (`4c41f6c`) implemented them. ADRs: [worktree-index-provisioning-adr](worktree-index-provisioning-adr.md).

**WatchRegistry** — A registry in the daemon. The registry owns runtime corpus discovery and reconciliation. The registry continues while the daemon operates. `handle_ground` registers each resolved corpus through `register_runtime_corpora`. A catch-up pass for a new registration runs in `spawn_registration_catch_up`. The pump stays active in degraded mode when the native debouncer cannot start (`mark_degraded`).
_Avoid_: Provisioner, index scheduler, background indexer
_Code_: `WatchRegistry`, `crates/hallouminate-daemon/src/watch/registry.rs`; `register_runtime_corpora`, `spawn_registration_catch_up`, `crates/hallouminate-daemon/src/watch/mod.rs`

**Content key** — The identity of one group of shared content rows in the `chunks` table. Schema 7 (#612) replaced per-root chunk rows with a split store. The `chunks` table holds content rows keyed by `content_key` and has no corpus or root column. The `root_files` table maps each `(corpus, root, file_ref)` to a content key. The key is a blake3 hash of the file `content_hash`, the file name, the derivation fingerprint (model, quantization, embeddings mode, schema version), and the prepared chunks. A worktree with byte-identical files writes map rows only and embeds nothing. The store embeds only content keys that have no stored rows. Orphan collection deletes content rows that no map row references.
_Avoid_: donor, cache entry. The donor term described the schema 6 vector copy, which #612 removed.
_Code_: `ContentKey::derive`, `crates/hallouminate-domain/src/indexer/content_key.rs:73`; `chunks_schema` and `root_files_schema`, `crates/hallouminate-adapters/src/lance.rs:280-324`; `LanceStore::prepare_batch` and `commit_batch`, same file lines 1763-1813; `delete_orphan_content`, same file line 2303

## Excluded concepts

LLM context (#284), full stale-page correction (#285), orphan cleanup (#286), confidence-gated reranking (#287), rendered-footnote changes, public response-shape expansion, and any database-first source-of-truth model are outside this proposal.[^spec]

[^spec]: [Issue #288 — specification and entity bindings](https://github.com/paulnsorensen/hallouminate/issues/288).
[^filesystem]: [design-rationale](design-rationale.md), “Filesystem is the source of truth; LanceDB is derived.”
[^claims]: `crates/hallouminate-domain/src/indexer/format.rs:180-190`; [claim-provenance-marks](claim-provenance-marks.md).
[^root-carriage]: `crates/hallouminate-domain/src/corpus/walker.rs:13-34`; `crates/hallouminate-domain/src/indexer/plan.rs:64-74`.
[^f001]: [Issue #284 — opt-in LLM context](https://github.com/paulnsorensen/hallouminate/issues/284).
[^f003]: [Issue #286 — orphan-row garbage collection](https://github.com/paulnsorensen/hallouminate/issues/286).

[^loop]: [Search reliability loop ADRs](search-reliability-loop-001.md), [production evaluation](search-reliability-loop-002.md), and [reranker representation](search-reliability-loop-003.md).

_Source: issue #288 entity bindings, PR #290 (landed), the approved search-reliability-loop spec, and PR #320 (landed) · Updated: 2026-08-09 · Supersedes: the 2026-07-25 draft that framed `search_text` / `CorpusKey` / schema-v4 as unshipped_

[^structure]: [PR #575](https://github.com/paulnsorensen/hallouminate/pull/575); `crates/hallouminate-domain/src/indexer/chunk.rs:7-92`; `crates/hallouminate-domain/src/indexer/format.rs:46-181`; `crates/hallouminate-adapters/src/lance.rs:151-158,943-996`.

[^page-fields]: `crates/hallouminate-domain/src/corpus/summary.rs` (`extract_page_summary`); `crates/hallouminate-domain/src/indexer/format.rs` (`describe_page`); `crates/hallouminate-domain/src/indexer/chunk.rs` (`ChunkStructure`).

[^chunk-limits]: `crates/hallouminate-domain/src/corpus/chunker.rs` (`ChunkLimits::body_after`); `crates/hallouminate-domain/src/indexer/format.rs` (`EMBED_CHUNK_LIMITS`, `HandlerRegistry::for_embedding`); store measured on 2027-01-02.

_Source: landed PR #575 · Updated: 2026-10-04 · Supersedes: schema 4 as the current store format; existing rebuild and source-of-truth rules remain unchanged._
