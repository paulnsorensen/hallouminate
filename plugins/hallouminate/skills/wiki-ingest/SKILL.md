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
- **Fan-out = haiku-tier** (the cheapest model). One sub-agent per candidate
  claim/topic: runs `ground` to
  find the nearest existing page, reads it, and returns the match, its similarity
  score, and the relevant existing lines. Retrieval and reading are fanned out;
  decisions are not.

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
- `missing` → create the page. For a source with no URL, first search for its exact title.
  Read each hit. Reuse a hit only when its `Canonical source:` line names the same source.
- `clash` → two or more pages claim the URL. Return `blocked` for the claim.
  List every page in the report. Write no page for the claim.
- Treat a search hit on the exact source title as a page to read, never as a reuse. A title
  match alone never reuses a page, because two sources can share a title such as "Pricing".
- Exit 2 means a bad argument. Fix the call. On any other failure, including a launcher failure
  (see Layer 1), report the error. Then run this complete fallback check before any create or
  reuse:
  - For a URL:
    - Run `list_tree { corpus, cwd }`. Then recursively enumerate every `sources/` Markdown page
      in the corpus, including nested directories, and ignore generated `index.md` files.
    - Run `read_markdown { corpus, path, cwd }` for every enumerated page. Read its first
      `Canonical source:` line outside code fences. A URL elsewhere or a title match does not
      count.
    - Apply the same URL normalization as `source-key`: lowercase the scheme and host, remove the
      fragment and one trailing path slash, and keep the case of userinfo, port, path, and query.
      `http` and `https` stay different.
    - Count the normalized matches. With zero owners, the status is `missing` and creation is
      allowed. With one owner, the status is `unique` and reuse of that exact path is allowed.
      With multiple owners, the status is `clash`: list every owner and return `blocked`.
    - If the listing, any read, or identity is inconclusive, return `blocked`. Create or reuse
      no page. Search ranking and phrase-hit counts cannot establish that no owner exists.
  - For a slug, run `read_markdown { corpus, path: "sources/<slug>.md", cwd }`. Only an explicit
    not-found result means the slug is not found and permits creation. Any other error is
    inconclusive and blocks the claim. On success, reuse the page only when its
    `Canonical source:` line names the same source. Otherwise, choose a different slug and
    repeat the check.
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

## Phase 2 — Locate (haiku, parallel)

Dispatch one fresh-context, read-only, haiku-tier sub-agent per atomic claim, all **in a single
message** so they run in parallel (for example Claude `Agent(...)`, Codex `spawn_agent`, OMP
`task(...)`). When the host has no sub-agent tool, the root runs the same contract inline for
each claim. Each sub-agent follows this contract:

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

Before journaling, verify the complete topic-and-source write set with the frozen probes:

1. Wait until every `add_markdown` write has reindexed. Then confirm the identity of each source
   page in the write set that has a canonical URL. Run `source-key --url` again. A slug source
   needs no second check, because the pre-write lookup settled its identity.
   - The check passes when the result is `unique` and lists the page just written.
   - When the command fails with an exit other than 2, report the error. Then run the complete
     fallback check from "Source pages and frozen retrieval probes".
     The check passes when exactly one normalized URL owner exists at the
     actual source-page path just written. Zero or multiple owners, an incomplete listing, an
     unreadable page, or an inconclusive identity fails the check.
   - When the check fails, compute the rollback set to a fixed point
     before restoring or deleting any page:
     - Start with the claims that wrote or link to the failed source page.
     - Add all claims that wrote an affected page.
     - Inspect each additional source page that those claims created or overwrote. If deleting
       that page, or restoring it without the cited source identity, would leave a dangling link,
       add this ingest's dependents of that source page.
     - Repeat until no claim joins the set. A newly added claim can affect more pages and sources.
   - For example, if A fails, B writes A's topic and creates source S2, C only cites S2, and D
     writes an unrelated page, roll back A, B, and C, and keep D.
   - Restore every overwritten page in the set from its oldest preimage. Delete every new page in
     the set. Keep independent claims.
   - Return `blocked` for each claim in the set. Append no row for its rolled-back writes. The
     source then gets no completion row, so the next run resumes it as `partial`.
2. Run the unchanged frozen probes of the claims that step 1 kept. Exact topic-identity probes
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
3. If any probe fails, revise only the H1, lead, headings, or section opening once. Do not add
   keyword lists. Rerun the identical frozen probes after that single bounded revision.
4. If the exact topic-identity probe still fails,
   restore every overwritten page from its preimage, delete every new page from the write set,
   return `blocked`, and do not append a journal row for the rolled-back writes.
5. A source-title probe miss is a warning, never a rollback. If only the source-title, natural,
   or central-claim probes still fail, preserve the valid pages and return
   `written-with-retrieval-warning`. Report each failed query, expected page, observed top three,
   and actual rank (including absent). Journal the final `retrieval-warning` disposition only
   after reporting data is complete.

Then **journal the decision** in `log.md` (append-only, never rewritten):

> `add_markdown { corpus, path: "log.md", under_heading: "Log", position: "append", content: <row>, cwd }`

where `<row>` is one log row `<date> · <source-hash> · <action> · <target path|—> · <summary>`
and `action ∈ {skipped-duplicate-hash, skipped-near-duplicate, merged, overwritten, new-page, conflict-flagged, retrieval-warning, ingested, findability-measure}`.
Log **every** decision — including Layer-1 hash skips (the row *is* the ledger Layer 1 scans) and
**every** flagged contradiction. If `log.md` is absent, scaffold it once with
`add_markdown { corpus, path: "log.md", content: "# Ingest Log\n\n## Log\n", overwrite: false, cwd }`, then append.
Whole-file rewrites of `log.md` are forbidden — the only writes are `under_heading: append` splices.

After every claim of the source has a final non-blocked disposition, append one completion row:
`<date> · <source-hash> · ingested · — · <claim count> claims`. Layer 1 reports `hit` only for
a source that has this row or a `skipped-duplicate-hash` row. Do not append it while a claim is
`blocked`, including a claim blocked by a `source-key` clash or a failed identity check; the next
run then gets `partial` and resumes the source. A Layer-1 `hit` run appends only its
`skipped-duplicate-hash` row.

The daemon reindexes each written file and refreshes ancestor `index.md` link lists
automatically; the marker rule in Phase 2 still applies. For edits made **outside** these tools,
run `index` to re-embed.

Done when every probe has a final disposition, every decision has one log row except writes
rolled back to `blocked`, and the source has its `ingested` row unless a claim is `blocked`.

## Phase 5 — Report (root / opus)

Summarize per claim in one table, then list every flagged contradiction by name:

```markdown
| Claim | Outcome | Page | Notes |
|---|---|---|---|
```

`Outcome` is one of: skipped / merged / overwritten / new / conflict-flagged /
written-with-retrieval-warning / blocked. For retrieval warnings, `Notes` gives the query,
expected page, observed top three, and actual rank. Note any page that's now large enough to split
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
