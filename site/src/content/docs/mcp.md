---
title: "MCP surface"
---

`hallouminate serve` starts a stdio MCP server. It is stateless beyond its
tool router; every tool call dials the local daemon over a Unix domain socket,
and `serve` auto-spawns the daemon if none is up.

Every tool call requires an absolute `cwd` for the active checkout. The server
validates and canonicalizes `cwd` before it loads configuration or contacts the
daemon. It does not use the server startup directory, MCP roots, or a session
working directory as a fallback.

## Corpus scoping

`ground` with no `corpus` searches **every** effective corpus and fuses the
results into a single ranked set. Every signal ranks the chunks of all corpora
together, so a page that leads its own corpus does not outrank stronger pages
of another corpus. The wiki for the repository containing the request's `cwd`
is the priority corpus: its pages win score ties and keep reserved slots in the
`top_files` cut. Every hit carries its own source corpus, and passing `corpus`
explicitly pins the search to that one corpus.

The other read-side tools (`read_markdown`, `list_files`, `list_tree`,
`backlinks`, `corpus_stats`) that omit `corpus` default to the wiki for the
repository containing `cwd` — `repo:<NAME>:wiki` for the deepest
`[[repository]]` whose `path` is an ancestor of `cwd`. When `cwd` sits under no
configured repo, the caller must name a corpus explicitly.

The mutating tools (`add_markdown`, `delete_markdown`) **always** require an
explicit `corpus`, to avoid accidental writes to the wrong wiki.

## The ten tools

### `list_corpora`

Every corpus the daemon knows about — explicit `[[corpus]]` entries plus
derived `repo:NAME:wiki` and `repo:NAME:corpus` corpora. Param: `cwd` (required
absolute path). Call this first to learn what's available.

### `list_files`

The files currently visible in a corpus, honoring its paths/globs/exclude
rules. Param: `corpus` (defaults to wiki-for-cwd). Returns an array of
`{path, absolute_path}`.

### `list_tree`

The same files as `list_files`, grouped into a `{path, absolute_path, files,
subdirs}` tree. Subdirs with no markdown beneath them are pruned. Use this for
progressive disclosure — navigate the wiki without reading every `index.md`
first. Param: `corpus` (defaults to wiki-for-cwd).

### `ground`

Semantic search. Embeds the query with the configured embedding model
(default `snowflake/snowflake-arctic-embed-s`), retrieves top chunks from
LanceDB, and rolls up per-file with breadcrumb context. Params: `query`
(required), `corpus`, `top_files`, `chunks_per_file`, `limit`, `snippet_chars`,
`footnotes`, `match`, `group_by`, `output`.
Returns a ripgrep-style outline in `content` and the full structured response
in `structuredContent.docs`. Defaults come from config: `top_files=5`,
`chunks_per_file=2`, `limit=50`. A snippet holds at most 240 characters of the
chunk, with each whitespace run collapsed to one space. `snippet_chars` trims
it further. Call `read_markdown` for the full text.

With no `corpus`, the union covers the wiki of the repository that holds
`cwd` and every corpus that the configuration declares: user `[[corpus]]`
entries, `[[repository]]` wikis, and `repo:<name>:corpus` source corpora when
configured. See [Corpus scoping](#corpus-scoping) for the ranking rules.

#### Response shape

`structuredContent.docs` maps each absolute path to `{ corpus, score, z_score,
summary, keywords, mtime, path, stale, chunks }`. Each chunk is `{ chunk_id,
heading_path, line_range, score, z_score, snippet, provenance: { corpus } }`,
and `provenance.corpus` names the source corpus of the chunk.

- When two corpora return the same absolute file, the second key is
  `<path> [<corpus>]`. That key is a label, not a filesystem path.
- `path` is the corpus-relative path that `read_markdown` and `add_markdown`
  accept. It is `null` when no corpus root matches. When two roots of one
  corpus hold the same relative path, `read_markdown` uses the first root that
  holds it, so a hit from a later root can read the wrong file. `add_markdown`
  and `delete_markdown` reject a corpus that has more than one root.
- `stale: true` means the file changed on disk after its last index, so the
  index can be stale.
- For hits and counts, the outline and each `structuredContent.docs` entry
  show the indexed page's `status` and `last_verified` when present.
  `status` is `draft`, `stable` or `deprecated`; the older values
  `reviewed` and `trusted` show as `stable`. `last_verified` is display
  text, separate from index freshness: the time of the latest valid entry in
  the page's `verified` key, or else its `last_verified` key. A valid entry
  has a nonblank `by`, and an `at` that is a date or an RFC 3339 time.
  `ground` omits dates over 512 bytes. If the reply would exceed the
  daemon's size limit, `ground` can omit page labels from both views to
  keep the results. Unindexed fallback hits and `output: "paths"` omit
  both labels.
- `z_score` is `null` unless the cross-encoder ran and the query has at least
  five candidates with different scores. See [Score](#score).
- `docs` is a map ordered by path, not by rank. Sort by `score` to rank files.

#### Page title, description, and tags

A Markdown page can hold `title`, `description`, and `tags` in its YAML
frontmatter, as Open Knowledge Format pages and many documentation sites do.

- The frontmatter `title` and the first H1 both count as the page title. A
  query of at most eight words that equals either one normally ranks as an
  exact title match.
- In the page `summary`, `title` replaces the first H1 and `description`
  replaces the first paragraph. Ranked search uses the summary, which holds at
  most 280 characters.
- `tags` is a list, or one string with commas between the tags. Ranked search
  uses the leading tags that fit in 120 characters.
- A value that is not text is ignored. If one of these keys appears twice, or
  its value cannot be read, all three are ignored. Phrase mode does not search
  these fields.

A page that is already indexed gets these fields when it changes. To apply
them to every page, run `hallouminate daemon stop`, delete the ground
directory, and run `hallouminate index`, which starts the daemon again.

#### Score

The default `score` is a reciprocal-rank-fusion (RRF) score. It derives from
rank and is not a similarity value. Top hits cluster near 0.02 to 0.07, and
scores are not comparable across queries. Do not threshold on it for dedup or
routing. The opt-in cross-encoder reranker (`search.crossencoder` in config)
replaces `score` with a raw model score, and `z_score` normalizes scores
within one query. Neither is a calibrated probability, so do not apply a
fixed threshold to either.

#### Cold start and lexical fallback

A cold or never-indexed corpus makes the first `ground` wait for the first
reconciliation, up to `search.cold_wait_ms`. The default is 10000 ms and the
maximum is 60000 ms. The wait applies to the first reconciliation only.

The first reconciliation still needs the corpus lock and a scan. Both count
toward the wait limit. If storage maintenance blocks writes, the watcher
defers updates instead of waiting for maintenance. If updates are still
deferred after the optional cold-start wait, `ground` reports
`index-reconciliation` even if the retry finishes before the response.
It also reports `index-coverage` if the coverage check finds an indexable
file with no indexed rows. The running daemon retries without a new request.

Every ranked `ground` (not `match: "phrase"`) also runs a lexical line-window
scan of the files that the indexer selects but that have no indexed rows. The
scan runs when the wait ended before the index was ready and when the index
lacks those files. A fallback hit has a `chunk_id` that starts with
`lexical-fallback:` and an empty `heading_path`. Fallback hits score below
every indexed hit. Their `stale` flag does not report index freshness,
because the hit reads the live file.

#### Phrase mode, pages, and counts

Set `match: "phrase"` for an exact lookup, such as a canonical URL or a
source title. Phrase mode uses bounded case-insensitive literal matching of
the whole query against chunk body text. The match ignores the heading
breadcrumb and the file summary, so inline markup in a heading, such as
`## Tax **Abatement**`, does not match as a phrase. It does not use BM25,
vector search, or the reranker. Stopwords, punctuation, quotes, `%`, and `_`
match literally. Each run of whitespace, such as a line break, a tab, repeated
spaces, or a non-breaking space, counts as one space in the query and in the
chunk text. A phrase that wraps across a hard line break therefore matches.
Hits rank by occurrence count, and `score` is that count.
The query must hold 1 to 512 characters and must not be only whitespace.
The `limit`, `chunks_per_file`, `top_files`, and 10,000-match scan cap can
restrict results. A `phrase-truncated` warning reports these limits. Do not
conclude absence or uniqueness from a truncated result.

Plain-text, JSON, and PDF chunks repeat about 12 percent of the chunk budget from the
previous chunk. A short phrase across a split point is then whole in one
chunk. Phrase mode counts each occurrence once, in the first chunk that holds
it.

Set `group_by: "page"` to return one entry for each PDF page (`page:N`
breadcrumb). The entry is the best chunk of the page, and `chunk_count` gives
the number of matched chunks on that page. `chunks_per_file` then caps pages.
Chunks without a page breadcrumb stay single entries.

Set `output: "counts"` with `match: "phrase"` to get coverage counts.
Each matched file carries `coverage: {chunks, pages}` and no chunks, snippets,
summary, or keywords. `pages` is `null` for a file without page breadcrumbs.
Counts ignore `top_files`, `chunks_per_file`, and `limit`. The 10,000-match scan
cap applies. A counts response lists at most 2,000 files and adds a
`counts-truncated` warning when more files match. A response over the IPC frame
limit returns an error. `output: "counts"` with `match: "ranked"` is rejected.

#### Warning codes

Each warning in a `ground` response carries a `code` and a `message`.

| Code | Meaning |
|---|---|
| `lexical-fallback` | The response holds fallback results for files with no indexed rows. |
| `lexical-fallback-truncated` | More than 1000 files have no indexed rows; the fallback did not search some of them. |
| `lexical-fallback-timeout` | The fallback ripgrep pass ran out of time. |
| `lexical-fallback-scan-timeout` | The indexable-file scan for the fallback ran out of time. |
| `lexical-fallback-failed` | The fallback could not list or search the files with no indexed rows. |
| `index-coverage` | Fewer files are indexed than the corpus selects. |
| `index-reconciliation` | Reconciliation is pending, failed, degraded, or not watched, or a folder of the pinned corpus does not exist. |
| `config-path-outside-repo` | The server skipped a configured path outside the repository root. |
| `cross-repo-union` | A union search resolved a name collision between repositories. |
| `crossencoder-unavailable` | The reranker was unavailable; ranking fell back to fusion order. |
| `rerank-timeout` | The reranker timed out; ranking fell back to fusion order. |
| `ripgrep-failed` | The ripgrep pass failed; ranking continued without its signal. |
| `ripgrep-timeout` | The ripgrep pass timed out; ranking continued without its signal. |
| `ripgrep-unresolved` | Ripgrep hits resolved to no indexed chunk. |
| `ripgrep-unparseable` | Ripgrep found matches in files whose paths are not UTF-8. |
| `phrase-truncated` | Phrase matching hit a scan cap or the result limit. |
| `counts-truncated` | A counts response lists fewer files than matched. |

Inspect `index-coverage`, `index-reconciliation`, and every `lexical-fallback*`
warning for the selected corpus before you treat zero or fallback hits as
absence. Incomplete retrieval does not show that knowledge is missing. Hits
from another corpus do not show coverage of the selected corpus. Complete file
coverage does not prove freshness or a complete reconciliation. Keep the
original `cwd` and the selected `corpus` fixed during recovery.

Set `output: "paths"` to use `ground` as a file locator. It works with both
`match` modes. The response has an empty `docs` object and a `files` array in
rank order. When no file matches, the response has no `files` field. Each entry
holds only `rank` (1-based), the corpus-relative `path`,
`corpus`, the file `score`, `stale`, and the `heading_path` and `line_range`
of the best chunk. When two entries of one response share a corpus and a
relative path, as two roots of one corpus can, those entries carry the absolute
path instead. Empty or absent fields are left out of the JSON. Rank follows file
score descending, then the wiki for `cwd` first, then path. Paths mode honors
`top_files` and `limit`. It ignores `chunks_per_file`, `snippet_chars`,
`footnotes`, and `group_by`. It skips the phrase rollup `phrase-truncated`
warning. The scan-level `phrase-truncated` warning from `limit` or the
10,000-match scan cap stays, because files can then be missing from the list.
Other warnings stay in the response. Read a relative `path` with
`read_markdown`. In a multi-root corpus, `read_markdown` reads the first root
that holds that path. `read_markdown` rejects an absolute `path`, so read those
files with a host file tool.

```json
{"query": "lantern", "took_ms": 12, "stats": {"hits": 14}, "docs": {},
 "files": [{"rank": 1, "path": "guides/lantern.md", "corpus": "docs",
            "score": 0.032, "stale": false,
            "heading_path": ["Lantern guide", "Procedure"], "line_range": [5, 7]}],
 "code": {}, "warnings": []}
```

### `add_markdown`

Atomic-write a markdown file to the corpus' first configured root, then refresh
just that file's LanceDB rows. For `repo:*:wiki` corpora it also rebuilds the
link list inside each ancestor `index.md` between the
`<!-- HALLOUMINATE:INDEX-START -->` / `<!-- HALLOUMINATE:INDEX-END -->`
markers — scaffolding a missing `index.md`, preserving prose outside the
markers, and leaving marker-less files alone. Params: `corpus`, `path`,
`content`, `overwrite` (default `false`). Symlinks and parent-dir escapes are
rejected by the sandbox. Returns advisory lint `warnings` (empty-destination
links, empty mermaid blocks, heading-level jumps) without blocking the write.

### `read_markdown`

Verbatim UTF-8 contents of a file in a corpus. Params: `corpus`, `path`. Use
this before `add_markdown { overwrite: true }` to inspect current content.

### `delete_markdown`

Unlink a file from the corpus' first root and prune its rows from the index.
Irreversible. For `repo:*:wiki` corpora it also re-walks the ancestor
`index.md`s so they no longer link to the deleted file. Params: `corpus`,
`path`.

### `index`

Bulk (re)build the LanceDB index for one or all corpora. Param: `corpus`
(optional; omit to rebuild every configured corpus). Use this when files were
touched outside hallouminate.

### `corpus_stats`

Index health statistics for one corpus: number of indexed files, total chunk
row count, newest index timestamp (`last_indexed_ms`, null when the corpus has
never been indexed), and how many on-disk files matching the corpus globs are
not yet indexed. Param: `corpus` (defaults to wiki-for-cwd, same resolution as
`list_files`). `structuredContent` is `{ corpus, indexed_files, total_chunks,
last_indexed_ms, unindexed_files }`.

### `backlinks`

Corpus-relative paths of every page that links to the given page via a
`[[wikilink]]`. Params: `corpus` (defaults to wiki-for-cwd, same as `ground`),
`path` (the target page's relative path). `structuredContent` is `{ corpus,
path, backlinks }`; `content` is a newline-joined list of backlink paths, or a
message noting there are none. Use this to find which pages reference a page
before renaming or deleting it.

## Migrating from the startup-cwd contract

Pass the active checkout as `cwd` on every request, including `list_corpora`:

```json
{"name":"list_corpora","arguments":{"cwd":"/workspaces/project"}}
{"name":"ground","arguments":{"cwd":"/workspaces/project","query":"release process"}}
```

Use corpus-relative document paths. Resolve each `globs` pattern from every
configured corpus root, not from the daemon startup directory or the filesystem
root:

```toml
[[corpus]]
name = "docs"
paths = ["/workspaces/project/docs"]
globs = ["guides/**/*.md"]
```

## Conventions for LLM authors

Markdown is stored verbatim — hallouminate imposes no schema. The convention
the indexer counts on:

- **One topic per file.** The chunker splits on H1/H2/H3 headings.
- **Search frontmatter on each new topic page.** Write `title` (same text as
  the H1), `description`, and `tags`, which
  [search reads](#page-title-description-and-tags), and `type`, which
  hallouminate ignores. Do not add them to `index.md` or `log.md`.
- **First non-blank line after the frontmatter is `# Title`.** The H1 is the
  breadcrumb root for every chunk and the gloss in the parent `index.md` link
  list.
- **File stem matches the slug** — lowercase, kebab-case, `.md`.
- **Idempotent writes** — `add_markdown` rejects existing files unless
  `overwrite: true`; `read_markdown` first so you don't clobber blind.

## Error mapping

| Daemon variant | JSON-RPC code | Meaning |
|---|---|---|
| `InvalidParams` | `-32602` | Caller input failures (bad corpus name, unsafe path, missing arg). |
| `Internal` | `-32603` | Server / transport faults, including "daemon unavailable". |

When the daemon is unreachable, calls return `-32603` — the MCP server does
**not** fall back to opening a local LanceDB handle, since that's exactly the
multi-process race the daemon exists to prevent.

## Request IDs

Each tool call gets one `request_id`, a 32-character lowercase hex string.
The server generates it before it contacts the daemon and sends it with each
daemon request of that call.

- On success, `structuredContent.request_id` holds the ID.
- On a tool error, `error.data.request_id` holds the ID.

The operations log uses this ID to join the `client_call` row of the server
with the `daemon_op` rows of the daemon. A batch `read_markdown` call sends one
daemon request per item, so its one `client_call` row joins one `daemon_op` row
per item that reached the daemon. On that row, `daemon_round_trip_ms` and
`response_bytes` sum the answered items only. Both are `null` when no item got
an answer, even when the outcome is `ok`. Quote the ID when you report a slow
or failed call. When `[logging] operations = false`, the server writes no row,
but the response still carries the ID.
See [Operations log](/hallouminate/operations-log/) for the row schema.

A call with a missing or `null` `cwd` fails parameter decoding before the tool
runs. It writes no operations-log row, and the error carries no `request_id`. A
relative `cwd` fails later, in the tool setup. It writes an `invalid_params`
`client_call` row, and the error carries `error.data.request_id`.
