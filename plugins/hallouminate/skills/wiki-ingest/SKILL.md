---
name: wiki-ingest
description: Folds new source material or a recorded fact into an existing hallouminate wiki, merging each claim into the page it extends. Use when the user says "add this to the wiki", "ingest these docs", "update the wiki with what we learned", "remember this", "record this decision", or invokes /wiki-ingest <path|topic>. Do NOT use to bootstrap an empty wiki (/wiki-init) or to answer a question (/wiki-query).
argument-hint: "[path|topic]"
---

# wiki-ingest — incremental ingest & update

A wiki is a **compiled knowledge representation, not a retrieval dump.** New material
doesn't get appended blindly — it routes to the page it belongs on, merges in, and
only spawns a new page when nothing covers it. The failure mode to avoid: dumping
raw content that leaves the real pages stale. A smaller, curated wiki beats a larger
unvetted one.

Every hallouminate MCP tool call takes a required `cwd`: the absolute path of
your own active checkout. In a git worktree, this can differ from the
harness's original directory. Pass the same `cwd` to every call in this skill.

**Agent topology (required):**

- **Root = opus-tier** (the strongest model the harness offers). Splits source
  material into atomic claims, decides route vs.
  merge vs. overwrite vs. new, judges contradictions, and writes the final entries.
  Every judgment call lives here.
- **Locators = lightweight sub-agents.** One per atomic claim runs `ground` to
  find the nearest existing page and returns the match, its similarity score,
  and relevant lines. Locators do not draft or check drafts.
- **Optional source drafting:** A new source page alone can use a separate drafter
  and checker. Both are read-only. Follow the check in Phase 4 before any write.

## Phase 1 — Hash and atomize (root / opus)

1. Take the source: the text after the skill name (a file path or topic). When that text is
   empty, use the pasted doc, conversation takeaway, or decision in the current turn.
2. Pick the corpus (`repo:{name}:wiki` or ask).
3. Run the Layer 1 hash check (Phase 3) on the whole source. A ledger `hit` ends the run for this
   source: write only its `skipped-duplicate-hash` log row (Phase 4), then report (Phase 5). A
   `partial` result does not end the run; continue with step 4.
4. Split the source into **atomic claims** — one topic each, the same granularity as a wiki
   page section. Don't ingest a 10-page doc as one blob.
5. Read `wiki-conventions.md` (the wiki's constitution) for slug/voice/merge rules.
   If absent, fall back to hallouminate's authoring conventions (one topic per file,
   H1 first line, kebab slug).

Done when the source passed Layer 1, every claim is atomic, and the probe query strings for each
claim are frozen.

### Source pages and frozen retrieval probes

When an atomic claim comes from durable external research, create or reuse one corpus-local
`sources/<slug>.md` page. Source-page identity is a direct key lookup, not a search rank. Before
you create the page, run the bundled `ingest-ledger source-key` command on the corpus's
`sources/` directory on disk (for a repo wiki, `<repo>/.hallouminate/wiki/sources`):

```bash
python3 <this-skill-dir>/scripts/ingest-ledger source-key <sources-dir> --url <canonical-url>
python3 <this-skill-dir>/scripts/ingest-ledger source-key <sources-dir> --slug <planned-slug>
```

- Pass `--url` when the source has a canonical URL. Pass `--slug` only when it has none.
- The command reads only the page files. It uses no index and no ranking, so it works with the
  daemon stopped. Output is one JSON object: `status` (`missing` / `unique` / `clash`) and
  `pages`, a list of `{path, h1, canonical_url}`. With no flag, the command lists every source
  page with `status: listing`. Phase 5 uses that mode.
- A page's URL is the URL on its `Canonical source:` line. A URL elsewhere in the page does not
  count. URLs compare after normalization: lowercase scheme and host, no fragment, and no single
  trailing `/`. `http` and `https` stay different.
- `unique` on `--url` → reuse that page. Do not create a duplicate.
- `unique` on `--slug` → read that page. Reuse it only when it records the same source.
  Otherwise, choose a new slug. Then run the lookup again.
- `missing` → create the page, after one more check. For a URL source, read `log.md` for
  `source-url-changed` rows whose old URL matches this URL after the same normalization. Read
  each page those rows name, and reuse the one that records the same source. For a source with
  no URL, first search for its exact title. Read each hit. Reuse a hit only when its
  `Canonical source:` line names the same source.
- `clash` → two or more pages claim the URL. Resolve it with **Resolve a URL clash** in Phase 4
  before you write any page for the claim.
- Treat a search hit on the exact source title as a page to read, never as a reuse. A title
  match alone never reuses a page, because two sources can share a title such as "Pricing".
- Exit 2 means a bad argument. Fix the call. On any other failure, including a launcher failure
  (see Layer 1), report the error. Then run the same command from the bundled source with `uv`,
  with the same flags:

  ```bash
  uv run --locked --project <this-skill-dir> \
    python <this-skill-dir>/ingest_ledger.py source-key <sources-dir> --url <canonical-url>
  ```

  This needs `uv` and, on its first run, network. If it also fails, apply **Block a source**
  (Phase 4): return `blocked` for the claims that cite the source and write no page for it.
  A search result cannot prove that no other page owns the URL,
  so never fall back to a search, and never reuse a page on a phrase or title match alone.
  - Never reuse a page on a phrase or title match alone.

The source page keeps this indexed retrieval spine in normal body text, with
source-appropriate evidence sections after it:

```markdown
# <Exact source title>

<Publisher/author>'s <source type>, published or last verified <date>,
supports <one-sentence contribution>.
Canonical source: [<exact title>](<URL>)

## <Source-appropriate heading>
<Supported claims, project relevance, and limitations>

_Source: <canonical URL> · Updated: <date>_
```

The exact title, publisher or author, source type, date, contribution, and canonical URL must all
be indexed body text. Frontmatter and footnotes may repeat them but cannot be their only location.
Every dependent topic page must also name the source and relevant claim in indexed prose and link
the corpus-local source page.

During claim decomposition, before any drafting, freeze the retrieval probes for every atomic
claim: the exact topic identity; two to four natural questions derived from the atomic claim
and source; the exact external-source title for a source page; and the source's central claim for
the dependent topic page. Phase 1 freezes the exact query strings only, because Phase 2 has not
yet located a page. Phase 3 binds the expected corpus-relative page and required rank to each
frozen probe after it decides the claim. Drafting and the repair pass must use these unchanged
probes; do not generate them from the finished prose.

## Phase 2 — Locate (parallel)

Dispatch one fresh-context, read-only locator per atomic claim in parallel. Use the
lowest-cost model the harness offers that can call `ground` and `read_markdown`.
If model selection is unavailable, use the harness's default sub-agent if it has
both tools. If no suitable sub-agent is available, the root runs the same contract
inline for each claim. Each locator follows this contract:

> Run `ground { query: "<claim topic>", corpus: "<corpus>", top_files: 3, chunks_per_file: 3, cwd }`.
> Return the best-matching existing page: its **corpus-relative path**, the file-level
> `mtime`, the file-level `score` and `z_score` (`DocFile.score`/`DocFile.z_score` — `z_score` is
> the Layer-2 banding signal; `None` unless the cross-encoder ran), and from the top chunk its
> `heading_path`, `line_range`, and
> `snippet`. (`ground` keys its `docs` by *absolute* path and `mtime` is file-level,
> not per-chunk — convert the key to the corpus-relative path, the same shape
> `read_markdown`/`add_markdown` take, since they reject absolute paths.) If the top
> score is low / nothing relevant, return `{ match: none }`. Do NOT edit anything —
> you only locate. If the match looks close, `read_markdown { corpus, path, cwd }` that
> page (relative path) and return the section that would be updated.

**Read `index.md` glosses to route, never rewrite them.** Before or within locate, read the
relevant `index.md`'s link list for page **glosses** — each link's gloss is the target page's H1
only (`ground` returns a richer `DocFile.summary`, H1 + lead). Use `list_tree` only to enumerate
the bare page inventory; it carries no glosses. Routing is `ground` `score` ordering
**cross-checked** against the gloss list, not
gloss-matching alone — vague glosses cause misrouting. The link list between
`<!-- HALLOUMINATE:INDEX-START -->` / `<!-- HALLOUMINATE:INDEX-END -->` is daemon-maintained;
the skill must **never edit inside those markers**. A short human-routing prose paragraph may be
kept *above* the start marker (outside it, so the daemon leaves it alone) and refreshed via a
normal `add_markdown` of the prose region; it must not duplicate the auto link list. **Exclude
`log.md` from routing** — it is a journal, never a merge target.

Done when every claim has a located page (with its read-back section) or `{ match: none }`.

## Phase 3 — Decide: 3-layer dedup (root / opus)

Run an **ordered, short-circuiting** three-layer pipeline. Layer 1 runs once per source in
Phase 1, before atomize; Layers 2–3 run here per claim. Each layer runs only if the previous one
did not decide. The bands are **numeric and named**; the units are hallouminate
`z_score`/`score`, **not raw cosine** — `ground` exposes no cosine between two texts.

### Layer 1 — Hash identity (deterministic; bundled CLI; runs in Phase 1)

Catches identical re-ingestion of a whole source before any embedding work. Run the bundled
command instead of hashing by hand. Its path is relative to this `SKILL.md` directory:

```bash
python3 <this-skill-dir>/scripts/ingest-ledger check <source-file> --ledger <ledger-file>
```

- `<source-file>` holds the whole source. When the source is not an existing file (a topic, a
  pasted document, or conversation material), write its exact text to a temporary file and pass
  that path.
- `<ledger-file>` holds the current `log.md`. Always `read_markdown { corpus, path: "log.md", cwd }`.
  When `log.md` exists, save its content to a temporary file and pass that path as `--ledger`.
  When `log.md` is absent, omit `--ledger`.
- Output is one JSON object: `source_id` (16 hex chars), `ledger` (`hit` / `partial` / `miss` /
  `absent`), `matches` (the count of matching rows), and `first_match` (the first matching log
  row, or `null`). A row matches when its second ` · `-separated field equals `source_id`.
  `hit` means a matching row has the action `ingested` or `skipped-duplicate-hash`. `partial`
  means rows match, but none has one of those two actions.
- The command collapses every whitespace run to one space and trims both ends before it hashes.
  It keeps case and markdown, so the same source always gets the same id.
- **`hit` → skip the entire source**, append a `skipped-duplicate-hash` row, report it. No
  `ground`, no page read/merge — the only write is the `skipped-duplicate-hash` log row.
- **`partial` → resume, do not skip.** An earlier run logged decisions for this source but did
  not complete it: a claim was `blocked`, or the run stopped. Continue with the full pipeline.
  Layers 2–3 skip the claims that already landed.
- **`miss` or `absent`** → continue (Phase 4 scaffolds `log.md` on first write).
- Exit 2 means an empty source or a bad argument; fix the call. Exit 3 with `cannot read source`
  or `cannot read ledger` means an unreadable input file; fix the path. Any other failure,
  including `cannot read lock`, a download or verify error, or a traceback, means the launcher
  cannot run; treat it as a miss and write `—` as the hash. The launcher needs Python 3.11+, and
  network on first run. Report the error. Layers 2–3 still dedup each claim.
- Ledger rows written under the old hand-computed hash may not match `source_id`. Such a source
  reads as `miss`, and Layers 2–3 dedup its claims.
- Hash identity is **whole-source**, not per-claim — the cheap exact-dup guard. Per-claim dedup
  is Layers 2–3.

### Layer 2 — Near-duplicate (numeric, primary signal `z_score`)

For each atomic claim that survived Layer 1, use the locate step's top `DocFile` `score` and
`z_score` (file-level — `z_score` drives the banding) plus the read-back section:

| Condition | Band | Decision |
|---|---|---|
| `z_score` present **and** `z_score ≥ 2.0` | **near-duplicate** | **Skip** unless the read-back section is missing a concrete sub-fact the claim adds; then → Layer 3 merge. |
| `z_score` present **and** `1.0 ≤ z_score < 2.0` | **merge band** | **Merge** into the matched section. |
| `z_score` present **and** `z_score < 1.0` | **novel** | → Layer 3 routing (new-page candidate). |
| `z_score` **absent** (`None`) | unnormalized | Fall back — see below. |

`z_score ≥ 2.0` means "≥2 std-devs above this query's candidate mean" — the most confident match
the corpus offers for that query.

**Fallback when `z_score` is `None`** (RRF-only / small corpus): the numeric skip is unavailable,
so **never skip on `score` alone**. Use the raw `score` *rank* (clear top hit? large gap to #2?)
**plus a verbatim-overlap check** — read the matched section and skip only if the claim's key
sentence appears near-verbatim (≥ ~90% token overlap). Otherwise treat as merge band. This keeps
the "don't blend, don't silently lose a fact" guarantee without a normalized number.

### Layer 3 — Route or create (numeric, signal `score` ordering)

Route claims that reach here (novel / merge-band) using `score` ordering cross-checked against the
`index.md` glosses (Phase 2):

- A **merge-band** claim folds into the matched page's section (Phase 4 merge loop).
- A **novel** claim with no page owning its topic → **new page** (Phase 4 new-page loop). A new
  page is the **last resort**.
- If a merge-band/near-dup claim *conflicts* with the section, hand to the Phase 3a judge — this
  layer routes; it does not re-implement contradiction detection.

**Calibration note (tunable, domain-dependent).** `ground` returns an RRF-fused `score` and a
per-query relative `z_score`. The cutoffs (`2.0`, `1.0`) are a starting point; adjust them when
sampled decisions look mis-banded.

**Phase 3a — contradiction (LLM-as-judge, root):** When the new claim conflicts with
an existing page, do NOT average them — blending produces confident wrong answers.
Judge: is the new source more authoritative or more recent (compare `mtime`, source
provenance)?

- **Newer + authoritative** → overwrite the stale assertion, and record what
  superseded what in the provenance footer's `Supersedes:` field (`Supersedes:
  <what> · <date>`).
- **Unclear** → keep both, mark the conflict inline (`> ⚠️ Conflicts with <other>:
  <summary> — needs human resolution`), and flag it to the user. Never silently pick.

Done when every claim has exactly one decision: skip, merge, overwrite, new page, or
conflict-flagged. Bind each frozen probe's expected corpus-relative page and required rank once
its decision is made, before any drafting.

## Phase 4 — Write (root / opus)

**Optional delegated draft for a new source page.**

When routing identifies a new `sources/<slug>.md` page, the lead may draft it
alone or delegate before the write loop. Never delegate a topic draft or an
update to an existing source. Routing is not permission to publish a draft.

Use fresh, separate contexts. Restrict both delegates to read-only tools where
available. Report when read-only access is enforced by the prompt alone.
Delegates return their work in their replies and write nothing.

1. **Drafter:** Read the original. Return a proposed page and the passages that
   support its claims.
2. **Checker:** Use a different agent from the drafter and the lead. Give it only
   the original or its location and the checking task. Do not share the draft,
   the drafter's notes or claims from the draft. Have it read the original and
   return independently supported claims, evidence locations or excerpts, and
   limits. A locator result, self-review or lead reread cannot serve as this check.
3. **Lead:** Read the original and compare both reports with it. Omit unsupported
   claims from the source and dependent topics. Drop local links supplied only
   by a delegate. A draft never authorizes a file read or copy. Before the local
   links step, omit links to files outside the approved inputs unless the user
   separately authorizes their import.

   Only the lead decides and writes, after both reports. If the check fails,
   is missing or is not independent, including when fresh contexts are
   unavailable, report the source and dependent claims as `blocked`. Do not
   publish them or switch to lead-only publication after a failed delegation.

Apply each decision through the safe update loop:

- **Merge/overwrite:** `read_markdown` the page → `backlinks { corpus, path, cwd }` →
  edit the section → `add_markdown { overwrite: true, cwd }`. (Read-before-clobber is
  mandatory; it's your rollback point. `backlinks` returns the pages that
  `[[wikilink]]` to this one — the pages that assume or build on it. If the edit
  changes a claim a backlink relies on, queue that page into the same ingest pass
  instead of leaving it silently stale.)
- **New page:** draft one-topic entry (H1 first line, kebab slug, lead-first,
  ~50–150 lines, code cited as `path:line`, shaped on the pack's
  `../../templates/wiki-entry.md`) → `add_markdown { overwrite: false, cwd }`.
- **Chunk context:** Every H2/H3 section must open self-contained: give enough subject and purpose for the section to remain clear when retrieved without surrounding sections. Name the domain concept in the opening sentence; do not make a heading, pronoun, or parent page carry all context. Breadcrumbs and file summaries may supplement this authored context, but do not generate index-time or per-chunk LLM context.
- **Local links:** if merged or new content links a local file outside the corpus
  (absolute path, `~`, or a relative path escaping the corpus root — the ingest
  source itself is the common case), copy that file into the corpus first
  (`add_markdown`, e.g. `sources/<slug>.md` — or a config-declared corpus it
  belongs to) and link the corpus-relative copy. Web URLs pass through; code
  stays a `path:line` citation, never a copied file.
- **Provenance footer on every touched page:**
  `_Source: <where this came from> · Updated: <date> · Supersedes: <if any>_`
  Freshness is a first-class signal — stale pages produce confident-wrong answers.

**Merge two pages.** A merge folds one page into a survivor and removes the other page. When
more than two pages are duplicates, merge each one into the same survivor.

1. `read_markdown` both pages. Fold the removed page's content into the survivor through the
   merge loop above, and send each assertion that conflicts with the survivor through Phase 3a.
   Rebase each relative Markdown link and footnote target in the moved content from the removed
   page's directory to the survivor's directory, so it still points at the same file.
   Then `add_markdown { overwrite: true }` the survivor. Record
   `Supersedes: <removed path> · <date>` in the survivor's provenance footer.
2. `read_markdown` the survivor again. Confirm that it holds every claim of the removed page,
   as text or as a flagged conflict.
3. Find every page that links to the removed page: `backlinks` on its path, a `ground` phrase
   search (`match: "phrase"`, `output: "counts"`, corpus pinned) for its file stem, and a scan
   of the wiki files on disk for the stem. `backlinks` sees only `[[wikilinks]]`, and the index
   does not search footnote definitions. Change a link only when it resolves to the removed
   page. A `[[wikilink]]` resolves by corpus-relative path, or by bare stem when only one page
   has that stem. A relative Markdown or footnote target resolves from the linking page's
   directory. The survivor's own `Supersedes:` footer also matches the stem and is not a link.
   Point every such `[[wikilink]]`, Markdown link, and footnote link at the survivor. A
   relinked page gets a new `Updated:` date and no log row of its own.
4. Then rebind every frozen probe of the run that expects the removed page to the survivor,
   with unchanged query strings. A rebound exact topic-identity probe whose query is not the
   survivor's H1 then requires the survivor within the top 3, like a natural question. Point
   every pending draft of the run that links the removed page at the survivor.
5. Delete the removed page with `delete_markdown`.
6. Append one row: `<date> · <source-hash> · pages-merged · <survivor> · removed <removed path>`.

When step 2 finds a missing claim, the link search returns a `counts-truncated` or
`phrase-truncated` warning, or a write after step 1 fails, stop the merge. Keep the removed
page, report the failed step and the action that would unblock it, and return `blocked` for
the claim. Append no `pages-merged` row. The source then gets no completion row, so the next
run resumes it as `partial`.

**Resolve a URL clash.** A `source-key` `clash`, before or after a write, never ends a claim by
itself. Resolve a clash at most once per claim. Read every page that claims the URL:

- When the pages record the same source, meaning the same title and the same publisher or
  author, merge them with **Merge two pages**. The survivor is the page with more inbound
  links, counted with the link search of merge step 3, then the lower path. Rerun
  `source-key --url` and require `unique` on the survivor. The claim cites the survivor. Then
  continue the claim.
- When the pages record different sources, give each page a distinct canonical URL that names
  its own source, such as a versioned, archived, or deep-link URL that the source itself
  publishes. Never invent a query string or a fragment; `source-key` drops fragments. Rewrite
  each page's `Canonical source:` line, rerun `source-key --url` on each new URL, and require
  `unique` on each. Append one row per page:
  `<date> · <source-hash> · source-url-changed · <page> · <old URL> → <new URL>`. The claim
  cites the page that records its own source, at that page's new URL. Then continue.
- When no distinct URL can be found for a page, or a recheck does not return `unique`, apply
  **Block a source** to the URL. End the report with a question that names every page, and
  ask the owner which page owns the URL.

**Source pages first.** Write source pages before the topic pages that cite them:

1. Write each new or changed source page in the write set. For each one with a canonical URL, run
   `source-key --url` again, or its `uv` fallback. A slug source needs no second check, because
   the pre-write lookup settled its identity.
   - The check passes when the result is `unique` and lists the page just written.
   - When the result is `clash`, resolve it with **Resolve a URL clash**.
   - When the check cannot run, or its result does not list the page just written, apply
     **Block a source** to that source page.
   - Keep the other source pages and claims. A source page that passed stays even when a claim
     that cites it is blocked; the next run reuses it.
2. Write the topic pages of the claims that are not blocked.

**Block a source.** Blocking stops every claim that depends on one source:

- Return `blocked` for every claim that cites it, and leave those claims out of every topic
  page.
- Before a write, write no page for the source. After a write, restore the source page just
  written from its preimage, or delete it when it is new.
- Report the failure and the action that would unblock it. Append no row for the rolled-back
  write. The source then gets no completion row, so the next run resumes it as `partial`.

Before journaling, verify the complete topic-and-source write set with the frozen probes:

1. Wait until every `add_markdown` write has reindexed. Then run the unchanged frozen probes of
   the claims that are not blocked. Exact topic-identity probes
   require the intended page at rank 1. The source-title probe also targets rank 1. Natural
   questions and central-claim probes require it within the top 3. Read the source-title rank
   with the bundled helper, from the active checkout. It ranks files by `score` and runs no
   search of its own:

   ```bash
   hallouminate ground --corpus <corpus> --format json --top-files 10 -- "<exact source title>" |
     python3 <this-skill-dir>/scripts/ingest-ledger title-rank /dev/stdin --expect sources/<slug>.md
   ```

   Output is `rank` (1-based, or `null` when absent), `top3`, and `status` (`ok` only at rank 1,
   otherwise `warning`). Exit 3 means the response cannot be read; treat it as a miss.
2. For each exact topic-identity probe, read every page in its top 3 other than the intended
   page; when the probe fails, this includes the page that ranked first. Source pages,
   `index.md`, `log.md`, and a page that only links to the intended page
   never count as the same topic.
   - When a page's H1 and lead name the same topic as the target page's H1 and lead, and each
     page covers that topic as a whole, it duplicates the target page. A page that covers the
     topic in one section of a broader page is never a duplicate, and neither is a target that
     holds the claim in one section. Merge a duplicate through **Merge two pages**.
     A page that existed before the run survives over a page this run created. When both or
     neither existed before the run, the page that ranked higher survives. Wait until the merge
     writes have reindexed; a `reconciliation pending` warning from `ground` means wait and
     search again. Then rerun every rebound probe. Merge at most once per probe.
   - When no page in the top 3 duplicates the target, a passing probe is done and a failing
     probe goes to step 3. A rerun after one merge that still fails also goes to step 3.
3. If any probe still fails, revise only the H1, lead, headings, or section opening once. Do not add
   keyword lists, and never retitle a page that existed before the run. Rerun the identical
   frozen probes after that single bounded revision.
4. A source-title probe miss is a warning, never a rollback, and so is any other probe miss after
   step 3, including an exact topic-identity miss. Preserve every written page and return
   `written-with-retrieval-warning`. Report each failed query, expected page, observed top three,
   and actual rank (including absent). Journal the final `retrieval-warning` disposition only
   after reporting data is complete.

Then **journal the decision** in `log.md` (append-only, never rewritten):

> `add_markdown { corpus, path: "log.md", under_heading: "Log", position: "append", content: <row>, cwd }`

where `<row>` is one log row `<date> · <source-hash> · <action> · <target path|—> · <summary>`
and `action ∈ {skipped-duplicate-hash, skipped-near-duplicate, merged, overwritten, new-page, conflict-flagged, retrieval-warning, pages-merged, source-url-changed, ingested, findability-measure}`.
Log **every** decision — including Layer-1 hash skips (the row *is* the ledger Layer 1 scans) and
**every** flagged contradiction. If `log.md` is absent, scaffold it once with
`add_markdown { corpus, path: "log.md", content: "# Ingest Log\n\n## Log\n", overwrite: false, cwd }`, then append.
Whole-file rewrites of `log.md` are forbidden — the only writes are `under_heading: append` splices.

After every claim of the source has a final non-blocked disposition, append one completion row:
`<date> · <source-hash> · ingested · — · <claim count> claims`. Layer 1 reports `hit` only for
a source that has this row or a `skipped-duplicate-hash` row; no other action counts as
completion. Do not append it while a claim is
`blocked`, including a claim blocked by an unresolved URL clash or a failed identity check; the
next run then gets `partial` and resumes the source. A Layer-1 `hit` run appends only its
`skipped-duplicate-hash` row.

The daemon reindexes each written file and refreshes ancestor `index.md` link lists
automatically; the marker rule in Phase 2 still applies. For edits made **outside** these tools,
run `index` to re-embed.

Done when every probe has a final disposition, every decision has one log row (including
every `pages-merged` row and every `source-url-changed` row) except writes rolled back to
`blocked`, and the source has its `ingested` row unless a claim is `blocked`.

## Phase 5 — Report (root / opus)

Summarize per claim in one table, then list every flagged contradiction by name:

```markdown
| Claim | Outcome | Page | Notes |
|---|---|---|---|
```

`Outcome` is one of: skipped / merged / overwritten / new / conflict-flagged /
written-with-retrieval-warning / blocked. For retrieval warnings, `Notes` gives the query,
expected page, observed top three, and actual rank. When a page merge removed a page, `Page`
names the survivor, `Outcome` is `merged` when the survivor existed before the run, and
`Notes` names the removed page and the survivor. Note any page that's now large enough to split
(one-topic-per-file drift).

### Source-title findability measure

Source-title rank is a periodic measure, not a gate. When the run wrote or reused at least one
source page, measure every source page after the claim table. Run the loop once, from the active
checkout. The loop runs one search per page, so it can take minutes. Run it in the background or
with a timeout of at least 10 minutes:

```bash
ledger=<this-skill-dir>/scripts/ingest-ledger
work=$(mktemp -d)
if ! python3 "$ledger" source-key <sources-dir> >"$work/pages.json"; then
  echo "measure not run: source-key failed"
else
  jq -r '.pages[]? | [.path, (.h1 // "")] | @tsv' "$work/pages.json" |
    while IFS=$'\t' read -r page h1; do
      if [ -z "$h1" ]; then
        jq -cn --arg page "$page" '{page: $page, rank: null, top3: [], status: "no-h1"}'
      elif hallouminate ground --corpus <corpus> --format json --top-files 10 --chunks-per-file 1 \
          --snippet-chars 1 -- "$h1" </dev/null >"$work/ground.json" &&
        python3 "$ledger" title-rank "$work/ground.json" --expect "$page" >"$work/rank.json"; then
        jq -c --arg page "$page" '{page: $page, rank, top3, status}' "$work/rank.json"
      else
        jq -cn --arg page "$page" '{page: $page, rank: null, top3: [], status: "error"}'
      fi
    done >"$work/ranks.jsonl"
  jq -s --slurpfile listed "$work/pages.json" '{pages: ($listed[0].pages | length),
    ok: (map(select(.status == "ok")) | length),
    errors: (map(select(.status == "error")) | length),
    misses: map(select(.status != "ok"))}' "$work/ranks.jsonl"
fi
```

- The last command prints one tally: `pages` (the pages that `source-key` listed), `ok`,
  `errors`, and `misses`. Every listed page has one line. A page with no H1 has status `no-h1`.
  A failed search has status `error`.
- If no tally prints, report the measure as not run. Append no row.
- If `errors` is above 0, report the measure as not run. Append no row.
- If `pages` is 0, report the measure as not run. Append no row. This run wrote or reused a
  source page, so an empty listing means a wrong `<sources-dir>`.
- Report every entry in `misses` with its status, rank, and top three. Change no page.
- Append one row: `<date> · — · findability-measure · — · <rank-1 count>/<page count>`.
  Use `ok` as the rank-1 count. Use `pages` as the page count.
