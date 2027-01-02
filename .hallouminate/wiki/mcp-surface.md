# MCP surface

`hallouminate serve` starts a stdio MCP server. The server stores its tool
router, not a startup directory. Every tool call requires an absolute `cwd`
for the caller's active checkout. The server validates and canonicalizes
that directory before configuration lookup or daemon work.[^workspace-cwd]

MCP roots, the startup directory, and a mutable session directory cannot
replace `cwd`. Invalid directories produce invalid-parameter errors.
Never pass the harness's original directory when work moves to another checkout.
Each request carries its own directory to the local daemon.
Since commit `87a7213`, `serve` auto-spawns the daemon if no instance is up.

Document arguments use corpus-relative paths. Absolute provenance paths identify
results but are not valid document arguments. Absolute paths and parent
traversal remain rejected.[^workspace-path]

## Default corpus

`ground` and the other read tools resolve an omitted `corpus` differently.
Do not describe them as one rule.

**`ground` unions.** With no `corpus`, `handle_ground`
(`crates/hallouminate-daemon/src/dispatch.rs`, `let union = req.corpus.is_none()`)
searches every effective corpus — the repo's own wiki, every `[[corpus]]`
entry, every `[[repository]]` wiki, and `repo:<name>:corpus` source corpora
when configured. The wiki for the repository containing `cwd` is the
`priority_corpus`. For hit output, equal scores favor this wiki when
selecting files. The `top_files` cutoff keeps up to two of its scored
files if other corpora would crowd them out. This reserve applies to
selection, not first place in the rendered results.[^union-selection]
Each hit carries `provenance.corpus`. The response adds a
`cross-repo-union` advisory warning. An explicit `corpus` restricts the
search to that corpus. The union default shipped in #117/#426.

**Other read tools default to wiki-for-cwd.** `list_files`, `list_tree`,
`corpus_stats`, `backlinks`, and (since 0.7.0) `read_markdown` resolve an
omitted `corpus` to `repo:<NAME>:wiki` for the deepest `[[repository]]`
whose `path` is an ancestor of cwd. When cwd doesn't sit under any
configured repo, the daemon falls back to the single-corpus / ambiguity
error and the caller must name a corpus explicitly.

**Mutating tools require `corpus`.** `add_markdown` and `delete_markdown`
never default, to prevent an accidental write to the wrong wiki.

Gotcha (2026-09, review of PR #492/#493): `SERVER_INSTRUCTIONS` in
`crates/hallouminate/src/mcp/tools.rs` told every connected agent that
`ground` defaults to wiki-for-cwd while the `ground` tool description in
the same file and the daemon both unioned. Agents omitted `corpus`, expected
local scope, got cross-repo hits, and filed them as "wrong wiki results".
That text mismatch — not scoping or ranking — was the mechanism. The fix
lands in PR #493. To search one corpus, pass `corpus` explicitly.
To skip inherited global corpora, set `inherit_global_corpora = false`
(see [config-layering](config-layering.md) and PR #492).

## Server instructions lead with a consumer loop

`SERVER_INSTRUCTIONS` in `crates/hallouminate/src/mcp/tools.rs` opens with a
numbered "Consumer loop" for agents that read the wiki. One test holds the
text to a 4,000-character budget. A second test requires the loop to end
within the first 2,000 characters. PR #879 cut the text from 7,545 to 2,557
characters.[^consumer-loop]

Why: Claude Code truncates server instructions after about 4.8K characters,
so the later sections never reached agents. Session logs also showed that
agents queried by page title, and that most editing sessions never called
`ground`. The loop tells an agent when to call `ground` and how to write the
query. It tells the agent to rank hits by file `score`, because
`structuredContent.docs` is a map and not a ranked list. It tells the agent
to read the top hit in full before it relies on the hit.[^consumer-loop]

The full authoring rules moved to the `add_markdown` tool description. Add
new agent guidance to the loop only when it fits the budget; put tool detail
in the tool description.[^consumer-loop]

## Tools

Every tool requires `cwd`, in addition to the arguments listed below.

### `list_corpora`

Returns every corpus the daemon knows about — explicit `[[corpus]]`
entries plus derived `repo:NAME:wiki` and `repo:NAME:corpus` corpora
from `[[repository]]` declarations. Requires `cwd`. Use this first to learn
what's available.

### `list_files`

Returns the files currently visible in a corpus, honoring its
paths/globs/exclude rules. Param: `corpus` (defaults to wiki-for-cwd).
Returns an array of `{path, absolute_path}`.

### `list_tree`

Same files as `list_files`, but grouped into a `{path, absolute_path,
files, subdirs}` tree rooted at the corpus' first configured path.
Subdirs without markdown anywhere beneath them are pruned so the tree
mirrors `list_files`. Param: `corpus` (defaults to wiki-for-cwd). Use
this for progressive disclosure — navigate the wiki tree without
reading every `index.md` first.

### `ground`

Semantic search. Embeds the query with the configured embeddings model
(default `snowflake/snowflake-arctic-embed-s`), retrieves top chunks from LanceDB,
rolls up per-file with breadcrumb context. Params: `query` (required),
`corpus` (omit to search the union; see Default corpus), `top_files`,
`chunks_per_file`, `limit`, `snippet_chars`, `footnotes`, `match`,
`group_by`, `output`. Returns a ripgrep-style outline in
`content` and the full structured response in `structuredContent.docs`.
A test caps the `ground` tool description at 1,500 characters. The response
shape, score, cold-start, and warning-code details live in
`site/src/content/docs/mcp.md`, not in the description.[^ground-description]

`footnotes` (`include` default / `exclude` / `only`, defined at
`crates/hallouminate-domain/src/footnotes.rs`) controls footnote visibility in
snippets only — it is a display filter, not a retrieval one. First-stage
retrieval already runs on footnote-stripped `search_text`, so `exclude` does
not change which chunks come back, only what you are shown; `only` is the
cheap way to pull a page's citation targets without reading the page.

#### Page labels in `ground` results

For hits and counts, `ground` shows the indexed page's `status` and
`last_verified` when present, in both the outline and
`structuredContent.docs`. These are page labels, not evidence of human
approval. `last_verified` is display text: the latest valid entry of the
page's `verified` key, or else its `last_verified` key. See
[wiki conventions](./wiki-conventions.md) for the page format. Check `stale`
for index freshness and use `read_markdown` for the current page.[^page-labels]

Paths output and unindexed fallback hits omit both labels. `ground`
also omits `last_verified` over 512 bytes and can drop labels from both
views to fit the reply limit. A missing label in search does not prove
it is absent from the page.[^page-labels]

#### `ground` defaults are 5 files and 2 chunks per file

A `ground` request without `top_files` or `chunks_per_file` returns at most
5 files and 2 chunks per file. `limit` stays 50. The values were 10 and 3
before PR #881. A request value overrides a `[search]` config value
(`top_files_default`, `chunks_per_file_default`), and that config value
overrides the built-in default.[^ground-defaults]

Why: session logs from 2026-10-18 to 2026-12-02 show that agents set
smaller values on almost every call. Of 623 Claude calls that set
`top_files`, 91% asked for 5 or fewer. Of 492 that set `chunks_per_file`,
91% asked for 2 or fewer.[^ground-defaults]

Gotcha: a baseline config from an older `hallouminate config init` pins
`top_files_default = 10` and `chunks_per_file_default = 3`. `merge_scalar`
in `crates/hallouminate-config/src/lib.rs` treats a layer value equal to
the built-in default as unset (see [[config-layering]] § Merge semantics).
After the default change, the two old lines count as user overrides, and
they keep the old caps. A repo value of 5 or 2 equals the new built-in
default, so it counts as unset and the old baseline value still applies.
Any other different repo value for either key fails as a scalar conflict.
Delete the two lines to get the new defaults. Issue #893 tracks
this.[^ground-defaults]

A new `config init` template leaves both keys out, and a test guards that.
Only a baseline from before PR #881 pins the old values.[^ground-defaults]

A `ground` snippet holds at most 240 characters even without
`snippet_chars`; `snippet_chars` trims it further.[^ground-description]

#### `ground` paths output locates files

`output: "paths"` makes `ground` a compact file locator. The CLI exposes it
as `hallouminate ground --output paths`. It works with both
`match` modes. The response always has an empty `docs` object. When one or
more files match, it also has a `files` array in rank order. When no file
matches, the response omits the `files` field; it does not send an empty
array.[^paths-output]

Each entry holds `rank` (1-based), `path`, `corpus`, the file `score`,
`stale`, and the `heading_path` and `line_range` of the best chunk. It has
no summary, keywords, snippets, chunk ids, or provenance. Paths mode honors
`top_files` and `limit`. It ignores `chunks_per_file`, `snippet_chars`,
`footnotes`, and `group_by`.[^paths-output]

`path` is corpus-relative, so `read_markdown` accepts it. When two entries
of one response share a corpus and a relative path, as two roots of one
corpus can, those entries carry the absolute path instead. `read_markdown`
rejects an absolute path; read those files with a host file
tool.[^paths-output]

#### Phrase mode matches the chunk body only

`ground` phrase mode (`match: "phrase"`) counts a literal phrase only in the
chunk body. The body is the chunk's own text without footnote definitions.
The breadcrumb and the file summary are not part of the body.[^phrase-body]

- **Ranking.** `search_phrase` scores each chunk by the occurrences of the
  lowercased, whitespace-collapsed phrase in its body. A chunk with zero body
  occurrences is dropped. A phrase that only the file summary holds therefore
  does not match every chunk of that file.[^phrase-body]
- **Scan filter.** `retrieve_phrase` in
  `crates/hallouminate-adapters/src/lance.rs` first filters on `search_text`.
  It then also requires the phrase in the body column `text`, or a `[^`
  footnote marker in `text`. The marker case keeps rows whose body match
  needs footnote removal (`tax[^1] abatement`).[^phrase-body]
- **Scan cap.** Summary-only and breadcrumb-only rows no longer use up
  `MAX_PHRASE_SCAN_ROWS` (10,000). The `phrase-truncated` cap warning reports
  *scanned chunks*, not matches.[^phrase-body]
- **Headings with inline markup.** The breadcrumb holds the heading as plain
  text, but the body holds the raw heading line. A heading such as
  `## Tax **Abatement**` no longer matches the phrase `tax abatement` through
  the breadcrumb.[^phrase-body]

Why: before #586, a phrase in the file summary or breadcrumb matched every
chunk of the file. Those rows filled the scan cap and pushed real body
matches out of the result. Use ranked `ground` when the words can occur only
in a heading path or summary.

### `add_markdown`

Atomic-write a markdown file to the corpus's single configured root, then
refresh just that file's LanceDB rows. For `repo:*:wiki` corpora, also
walks ancestor directories from the corpus root down to the new file's
parent and rebuilds the link list inside each `index.md` between
`<!-- HALLOUMINATE:INDEX-START -->` and `<!-- HALLOUMINATE:INDEX-END -->`
markers. A missing ancestor `index.md` is scaffolded; prose outside the
markers is preserved verbatim; files without markers are left alone
(the author opted out).

Params: `corpus`, `path`, `content`, `overwrite` (default `false`).
Symlinks and parent-dir escapes are rejected by the sandbox at
`crates/hallouminate-domain/src/corpus/sandbox.rs`.

#### Surgical edit modes

`add_markdown` is not whole-file-only. Three mutually exclusive optional
params switch `content` from "the whole file" to "the fragment", each
requiring the file to already exist
(`crates/hallouminate-daemon/src/dispatch.rs::handle_add_markdown`):

| Param | `content` means | Failure modes |
|---|---|---|
| `under_heading` (+ `position`: `append` default / `prepend`) | text spliced into that heading's section, matched on rendered heading text at any level | heading not found; heading ambiguous |
| `replace_lines` `{start, end}` (1-based, inclusive) | the replacement body for that range | out of range; `start > end` |
| `replace_match` | the replacement for the UNIQUE literal occurrence | 0 matches (not found); >1 (ambiguous) |

An `under_heading` splice adds only the newlines that are missing: enough for
one blank line between the fragment and its neighbours, or one newline when the
fragment ends the file. A CRLF pair counts as one newline. The splice never
removes text outside the fragment, so surplus newlines that the page already has
stay. An added blank line at the end would make `git diff --check` report
`new blank line at EOF`.

Prefer these over `overwrite: true` for a targeted change — re-sending a
whole page to fix one paragraph is how concurrent authors clobber each
other, and the ambiguity errors are the point: they refuse rather than
guess. All three ignore `overwrite`; they compose the new file in memory
and then take the whole-file write path, so the rest of the contract
(atomic write, sandbox, ancestor `index.md` rebuild) is identical.

#### Advisory lints on write

Every write runs four lints over the **composed** file — markdown
structure, frontmatter, inline [claim marks](./claim-provenance-marks.md), and `[[wikilink]]`
resolution (`lint_markdown` / `lint_frontmatter` / `lint_claim_marks` /
`lint_wikilinks`). They are advisory only: warnings ride back in the
response and the write still lands verbatim. This is deliberate — a lint
that blocked the write would make the tool refuse content it cannot
actually prove wrong, and an author who is mid-refactor would be unable
to land a page that links to a sibling not yet written. See
[wiki-conventions](wiki-conventions.md) for the wikilink rules the lint
enforces. If listing the corpus fails, the wikilink lint is skipped with
a log warning rather than failing the write.

### `read_markdown`

Read verbatim UTF-8 contents of a file in a corpus. Params: `corpus`
(defaults to wiki-for-cwd), `path`, `line_numbers` (default `false` —
`cat -n`-style gutters in the text block for citing `path:line`; structured
`content` stays verbatim), `footnotes` (`include` default / `exclude` /
`only`). Returns the on-disk text, not the chunked index view. Use this
before `add_markdown { overwrite: true }` to inspect current content.

The dedicated `get_footnote` tool was **removed in 0.7.0** (breaking); its job
is now `read_markdown` with `footnotes: "only"`, which returns just the
definition lines. This shrank the surface from eleven tools to ten.

### Markdown batches

The existing `read_markdown` and `add_markdown` tools also accept an `items` array containing 1–20 items.
Each batch shares one absolute `cwd` and one corpus selection.
Writes require `corpus`; reads retain the wiki-for-cwd default.
Do not mix singular fields with `items`, or place checkout and corpus selectors inside items.
Results preserve input order and contain each item's index, path, and result or error.[^batches]

Read items retain independent `line_numbers` and `footnotes` settings.
The MCP adapter sends separate sequential read RPCs to avoid the aggregate 4 MiB response limit.
Write batches use one daemon request.
The daemon runs existing write handlers sequentially, without an outer mutation lock.
Each handler retains its existing path checks and mutation guards.[^batches]

Batch writes are not transactions.
An item failure does not stop later items or undo earlier writes.
The daemon does not isolate the batch from other clients.
Envelope, item-count, selector, and request-frame checks occur before writes.
A serialized write batch, including its newline, must not exceed the 4 MiB IPC frame limit.
Larger requests fail before any write, even when they contain no more than 20 items.
A malformed successful item response becomes an item-local uncertainty error; other known outcomes remain available.
Transport failures, malformed response envelopes, and incorrect result counts can leave batch completion uncertain.
Inspect affected files before retrying; the client does not replay writes automatically.[^batches]

### `delete_markdown`

Unlink a file from the corpus' first root and prune its rows from the
index. Irreversible. For `repo:*:wiki` corpora, also re-walks the
ancestor `index.md`s so they no longer link to the deleted file.
Params: `corpus`, `path`.

### `index`

Bulk (re)build the LanceDB index for one or all corpora. Params:
`corpus` (optional; omit to rebuild every configured corpus). Use this
when files were touched outside hallouminate — `add_markdown`'s
auto-reindex only covers writes that went through the MCP.

### `corpus_stats`

Index health for one corpus: indexed file count, total chunk rows, the newest
index timestamp (`last_indexed_ms`, null when never indexed), and how many
on-disk files matching the corpus globs are not yet indexed. Param: `corpus`
(defaults to wiki-for-cwd, same resolution as `list_files`). `structuredContent`
is `{ corpus, indexed_files, total_chunks, last_indexed_ms, unindexed_files, warnings }`.
The `warnings` array reports zero-match include and exclude patterns per root.
Human text renders the same advisories. An empty array means no advisories apply.
Selection warnings do not certify index freshness.[^selection]

### `backlinks`

Return the corpus-relative path of every page that links to a given page via
a `[[wikilink]]`. Params: `corpus` (defaults to wiki-for-cwd), `path`.
`structuredContent` is `{corpus, path, backlinks, warnings}`.

Backlinks are computed by a **live filesystem scan**, not from the LanceDB
index (`crates/hallouminate-daemon/src/dispatch.rs::handle_backlinks` reads
every corpus file on a `spawn_blocking` thread). So the answer reflects the
tree as it is on disk right now, even for pages edited outside the MCP and
never reindexed — the one tool whose result cannot be stale relative to the
files. The cost is O(corpus) reads per call; don't poll it.

Resolution mirrors `add_markdown`'s wikilink lint (both go through
`resolve_slug` in `crates/hallouminate-domain/src/corpus/validate.rs`), so
the two never disagree about what a target names. Asking for
`guides/setup.md` matches both `[[guides/setup]]` and the bare `[[setup]]`
— unless some other page also has the stem `setup`, in which case the bare
form is ambiguous and only the full-path form counts. Targets are matched
case-insensitively with `.md` stripped, `[[target|alias]]` matches on the
target, and links inside fenced code blocks are ignored so an example in a
doc isn't mistaken for a real link. A file the scan cannot read produces a
`warnings` entry and a partial result rather than an error.

## Wiki-query recovery from incomplete index reconciliation

Wiki-query recovery remains bounded when index reconciliation is incomplete.
Ground outline warnings appear immediately after the query summary, before document snippets.
Warning-free outlines and structured responses retain their existing shape.
Ripgrep diagnostics explain candidate-pool drops and truncation without changing ranking.[^retrieval]

The wiki-query workflow distinguishes incomplete retrieval from missing knowledge.
Keep the original `cwd` and corpus throughout recovery.
When evidence is insufficient, allow at most one corpus statistics call per sub-question.
Allow at most one identical Ground retry only when file coverage is complete.
If evidence remains insufficient, use at most one tree listing and five fallback page reads.
This fallback also applies after a permitted retry leaves insufficient evidence.
Reuse a tree already supplied by the root; do not request it again.
Count fallback pages, not batch calls. Normal citation verification reads are outside this recovery budget.
Do not poll, index, write, or broaden the corpus during this recovery.
Retain any unresolved reconciliation warning in the answer.[^retrieval]

## Error mapping

The MCP transport maps daemon `ErrorKind` variants to JSON-RPC codes:

| Daemon variant | JSON-RPC code | Meaning |
|---|---|---|
| `InvalidParams` | `-32602` | caller-supplied input failures (bad corpus name, unsafe path, missing required arg) |
| `Internal` | `-32603` | server / transport faults |

Anything that fails before the daemon returns a typed envelope
(transport error, decode failure, daemon unavailable) collapses to
`-32603` so MCP clients don't misinterpret a network flake as user
error.

Two `InvalidParams` misses are **self-enriching** so a caller resolves them in
zero extra round trips — see [not-found-suggestions](not-found-suggestions.md):
an unknown `corpus` lists the configured corpora plus a "did you mean" closest
match, and a `read_markdown` path miss appends the nearest existing directory's
entries and top fuzzy filename matches.

## Multi-root corpora

A multi-root corpus is **read- and search-only**. `add_markdown` and
`delete_markdown` no longer silently pick the first root — `require_single_root`
(`crates/hallouminate-daemon/src/dispatch.rs`) rejects the mutation at request
time with `InvalidParams` naming the root count. Writing to whichever root
happened to be listed first was the worse failure: it looked like it worked.
Config validation was deliberately left alone, so a multi-root corpus still
loads fine — it just refuses mutations.

Reads resolve across **every** root, in `corpus.paths` order, returning the
first root under which the relative path is an existing regular file reached
without traversing a symlinked component (`resolve_read_root` in
`crates/hallouminate-domain/src/corpus/sandbox.rs`). This closed a split
surface where `ground` and `list_files` walked all roots but `read_markdown`
resolved only `paths[0]`, so a file could be searchable yet unreadable. The
probe is non-mutating — unlike the write path it never creates intermediate
directories, so probing a root that lacks the file leaves it untouched. A
symlinked component is a hard stop surfaced immediately, not a reason to try
the next root.

`list_tree` is still first-root-only: its tree is keyed on the first
configured root, so files under `paths[1..]` are dropped from the tree even
though `list_files` and `ground` see them.

Keep one root if you can. Everything above is the cost of not doing so.

## When the daemon is unreachable

Tool calls return `-32603` with the message "daemon unavailable: …".
The MCP server does NOT fall back to opening a local LanceDB handle —
that's exactly the multi-process race the daemon exists to prevent.

[^workspace-cwd]: crates/hallouminate/src/mcp/tools.rs::validate_cwd and HallouminateTools::tool_setup; https://github.com/paulnsorensen/hallouminate/issues/453
[^workspace-path]: crates/hallouminate-domain/src/corpus/sandbox.rs; crates/hallouminate/src/mcp/tools.rs::SERVER_INSTRUCTIONS
[^selection]: crates/hallouminate-daemon/src/dispatch.rs::handle_corpus_stats; crates/hallouminate/src/mcp/tools.rs::corpus_stats

[^batches]: crates/hallouminate/src/mcp/tools.rs::add_markdown_batch and ::read_markdown_batch; crates/hallouminate-daemon/src/dispatch.rs::handle_add_markdown_batch; crates/hallouminate-daemon/src/client.rs::DaemonClient::call_raw and ::call_raw_with_timeout
[^retrieval]: crates/hallouminate-domain/src/ground/format.rs::render_outline; crates/hallouminate-domain/src/search.rs::search_fused; plugins/hallouminate/skills/wiki-query/SKILL.md
[^union-selection]: crates/hallouminate-domain/src/ground/orchestrate.rs:352-365,566-575,630-697; crates/hallouminate-domain/src/ground/format.rs:100-113
[^phrase-body]: crates/hallouminate-domain/src/search/phrase.rs::search_phrase_in and ::body_occurrence_count; crates/hallouminate-adapters/src/lance.rs::retrieve_phrase_with and test retrieve_phrase_scans_body_text_not_summary_only_rows; PR #586

[^ground-description]: crates/hallouminate/src/mcp/tools.rs (`ground` tool description and test `ground_description_stays_short_and_names_the_key_fields`); site/src/content/docs/mcp.md; PR #878
[^ground-defaults]: crates/hallouminate-config/src/lib.rs (`DEFAULT_TOP_FILES`, `DEFAULT_CHUNKS_PER_FILE`, `merge_scalar`); crates/hallouminate/src/cli/config.rs test `default_template_leaves_file_and_chunk_caps_to_built_in_defaults`; PR #881; https://github.com/paulnsorensen/hallouminate/issues/893
[^page-labels]: site/src/content/docs/mcp.md:86-98; PR #954
[^paths-output]: crates/hallouminate/src/mcp/tools.rs::GroundParams (`output`); crates/hallouminate-domain/src/ground/orchestrate.rs::into_paths; PR #882
[^consumer-loop]: crates/hallouminate/src/mcp/tools.rs::SERVER_INSTRUCTIONS and tests `server_instructions_fit_the_length_budget` and `consumer_loop_leads_server_instructions`; PR #879

_Source: PR #561, issue #453, PR #586, and PRs #878, #879, #881, #882, #954 · Updated: 2026-12-15 · Supersedes: singular-only markdown call documentation, first-root write wording, phrase matching on breadcrumb or summary text, and the 10-file, 3-chunk `ground` defaults_
