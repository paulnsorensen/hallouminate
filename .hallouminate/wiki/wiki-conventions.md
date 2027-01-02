# Wiki conventions for LLM authors

You — the LLM writing wiki entries via `add_markdown` — are bound by a
few conventions hallouminate counts on. They are echoed from
`SERVER_INSTRUCTIONS` in `crates/hallouminate/src/mcp/tools.rs` plus practical
extensions.

## One topic per file

A wiki entry is a slice of knowledge with a clear scope. If you find
yourself drafting two unrelated topics in one file, split them. The
chunker breaks markdown by H1/H2/H3 headings — a file with two H1
sections will still chunk, but ground retrieval will rank both
sections together and that's almost never what you want.

## Retrieved sections must stand alone

Every H2/H3 section must open self-contained: give enough subject and purpose for the section to remain clear when retrieved without surrounding sections. Name the domain concept in the opening sentence; do not make a heading, pronoun, or parent page carry all context.

Breadcrumbs and file summaries may supplement this authored context, but do not generate index-time or per-chunk LLM context; issue #284 remains deferred.[^chunk-context]

## First non-blank line is the H1

The first non-blank line of every wiki entry — or, when the page has a
frontmatter block, the first non-blank line after its closing `---`
fence — must be `# Topic Name`.
The chunker uses the H1 as the breadcrumb root for every chunk in the
file. Skip the H1 and breadcrumbs degrade to just sub-headings, which
makes `ground` results less navigable. The auto-index also reads each
file's first H1 to use as the trailing gloss on its link entry, so a
missing H1 leaves the file's row in the parent index ungloss'd.

## File stem matches the slug

Topic "Corpus walker" → file `corpus-walker.md`. Lowercase, kebab
case. No spaces, no capitals, no extensions other than `.md`. The file
stem is what other wiki pages link to and what shows up in `ground`
outline paths.

## Search frontmatter on every new page

Every new wiki page opens with four frontmatter keys from the Open
Knowledge Format: `type`, `title`, `description` and `tags`. Search uses
the last three to find the page. `type` is for other readers of the
format; hallouminate ignores it.[^authoring]

```markdown
---
type: Decision
title: "Page leases"
description: "A page lease expires after 30 seconds, so a crashed writer cannot block a page."
tags: ["mutex", "stale lock", "concurrency"]
---
# Page leases
```

- `title` is the same text as the H1, and the H1 stays. Each one counts as
  the page title in search.
- `description` is one sentence that states the conclusion of the page. In
  the page summary, which holds 280 characters, `title` and `description`
  replace the H1 and the first paragraph. A vague description hurts search.
- `tags` are words that a reader would search for and that the page text
  does not use. Search reads the leading tags that fit in 120 characters.
- `type` names the one question that the page answers: `Concept`,
  `Decision`, `Policy`, `Playbook`, `Gotcha`, `Research`, `Reference` or
  `Goal`. Use `Concept` if no other value fits.
- Put `title`, `description` and each tag in double quotes. An unquoted
  tag such as `[SAML]` is dropped without a warning. Write each key once: if
  one of the three search keys appears twice, indexing ignores all three,
  and `add_markdown` does not warn.[^frontmatter]
- `index.md` and `log.md` do not get the keys. They are navigation and a
  journal, and must not outrank topic pages.
- A roadmap goal is an ordinary page with `type: Goal` and no extra keys. Its
  path gives the slugs, and its prerequisites are links. We dropped the
  milknado import keys because one format must serve all readers.[^goal-format]

An edit of an old page does not add these keys. If the page has them, keep
them correct.

## Optional frontmatter (lifecycle + provenance)

The frontmatter block of a page is a leading `---` fence on line 1,
key/value lines, then a closing `---` fence. It **may** also carry
lifecycle and provenance metadata. These fields are all optional, and
most pages have none.

```text
---
status: stable          # draft | stable | deprecated
owner: cheese-team
verified:
  - { by: "human:ada", at: "2026-01-02" }
confidence: high
sources:
  - https://example.com/source
---
# Topic Name
```

The lifecycle states are `draft`, `stable` and `deprecated`, parsed
case-insensitively. They are the Open Knowledge Format values, because a
reader of that format treats any other value as not current. The older
`reviewed` and `trusted` read as `stable`. A review goes in `verified`, with
who did it and when; never invent one. `ground` shows the latest valid entry
as `last_verified`, or else the older `last_verified` key. An entry without a
nonblank `by`, or whose `at` is not a date or an RFC 3339 time, does not
count, even when it is newer. Indexing removes a parsed
frontmatter block from chunk text and keeps citations on their original
lines. Unknown keys are ignored. A malformed YAML block stays in the
body with a warning. A mistyped `last_verified` does not discard a
valid `status`.[^frontmatter]

`ground` shows indexed page labels, while `wiki-audit` reads the current
page. Neither `status` nor `verified` proves who checked a claim or
whether the evidence supports it. See [MCP surface](./mcp-surface.md)
for when search omits labels.[^evidence]

## Checking a claim and recording an owner answer

Run `wiki-audit` only on request. Call a claim **Agent-verified** only
when you can cite an original passage that supports it. Check local paths
and line ranges separately. Report broken references apart from uncertain
ones. These checks never block normal writes.[^evidence]

If only the owner can fill a factual gap or make a decision, ask about
the exact statement. The audit can finish without an answer. For an
explicit answer, add a bullet under `## Audit` on that page. Name the
section and statement. Use “confirmed” for a fact and “chose” for a
decision. Keep the original prose and labels. This is ordinary Git
history, not an identity check or a record of who read the page.[^answer]

Use the complete fresh page as `replace_match` and the proposed page as
`content`. A unique match can survive a concurrent append, so compare
the full read-back with the proposal before reporting success. Never
retry a stale answer as an unconditional overwrite.[^answer]

## Shared skill instructions

When copying the wiki skills without the full plugin, keep
`skills/references/` beside the skill directories. Resolve each guide
relative to the installed `SKILL.md`, not the checkout being documented.
The guides share procedures, not permissions. For example, `wiki-query`
checks passages only in the selected wiki, even when a page cites an
external source.[^guides]

## Who approves wiki text

- `wiki-init` saves only the exact interview excerpts the owner approves
  for the agreed source page. Link to it from the relevant topics rather
  than repeating the quotes.[^interview]
- `wiki-ingest` can delegate a new source page draft. A different agent
  checks the original without seeing the draft. The lead reads the
  original, compares both reports and alone decides what to write.[^draft]
- `wiki-roadmap` preserves final owner wording. If the agent drafts either
  Intent or Acceptance, show both together and get approval for that
  exact pair before saving.[^goals]
- `wiki-ingest` never changes Intent or Acceptance in a roadmap goal without
  the owner's approval of the exact new text. A source is not approval.
  Without approval, it leaves the goal file as it is and reports the
  proposed change.[^goal-ingest]

## Idempotent writes

`add_markdown` rejects existing files by default. To update:

1. `read_markdown` to inspect current content.
2. Decide what changes.
3. `add_markdown` with `overwrite: true`.

This is intentional — it forces a look at current state before
clobbering, so concurrent authors don't silently lose each other's
edits.

`overwrite: true` is the blunt instrument, and it is rarely the right one.
For a targeted change, use one of `add_markdown`'s surgical edit modes —
`under_heading` (+ `position`), `replace_lines`, or `replace_match` — where
`content` is the fragment rather than the whole file. Details in
[mcp-surface](mcp-surface.md). The reason to prefer them is not keystrokes:
a whole-file rewrite silently discards any edit that landed between your
`read_markdown` and your write, whereas `replace_match` fails loudly if the
text it was told to replace is no longer uniquely there.

## Where this wiki lives

`.hallouminate/wiki/` inside this repo. Indexed as the
`repo:hallouminate:wiki` corpus, derived from the `[[repository]]
name = "hallouminate"` entry in the XDG baseline. Writes go to the
first (and only) configured root.

## Tree layout & progressive disclosure

Use subdirectories to group related entries. `add_markdown` accepts
nested paths (`adapters/lance.md`) and creates parent directories
on demand. Recommended shape:

- Top-level files for foundational topics (`architecture.md`,
  `mcp-surface.md`, `wiki-conventions.md`).
- Subdirectories per concern (`adapters/lance.md`,
  `adapters/mcp.md`, …).

Every directory carries an `index.md`. The first H1 names the
subtopic; the body holds curated prose plus a link list to siblings
and children. Consumers either navigate via `list_tree` (which exposes
the structure machine-readably) or browse `index.md` files top-down.

### Auto-maintained link list

The daemon scaffolds and maintains the LINK LIST inside each
`index.md` between markers:

```markdown
# Topic — index

Curated prose lives outside the markers and is preserved verbatim.

<!-- HALLOUMINATE:INDEX-START -->
- [some-page](./some-page.md) — H1 of some-page.md
- [subdir/](./subdir/index.md) — H1 of subdir/index.md
<!-- HALLOUMINATE:INDEX-END -->

More prose down here also survives.
```

After every `add_markdown` / `delete_markdown` against a
`repo:*:wiki` corpus, the daemon walks from the corpus root down to
the new file's parent. For each ancestor dir:

- If `index.md` is missing, scaffold one with the H1 + empty marker
  block, then populate it.
- If `index.md` exists and has both markers, rewrite the link list
  between them. Everything outside the markers is preserved.
- If `index.md` exists but has no markers, leave it alone — the author
  opted out.

To opt out per file, remove the marker pair from your `index.md`. To
opt out per directory entirely, just don't create an `index.md` and
remove the markers from any parent dir's index that might point at it
(or leave them — the parent's link list will still show the subdir if
it contains markdown).

### Link convention

- `[stem](./stem.md)` for files in the same directory.
- `[subdir/](./subdir/index.md)` for child directories.
- Relative paths only — the wiki should survive moves of the whole
  directory.

### `[[wikilinks]]` are the machine-readable link form

Markdown links above are for humans reading the file. `[[target]]` is the
form hallouminate itself understands: it is the *only* syntax the
`backlinks` tool scans for, and the only one `add_markdown`'s wikilink lint
checks. A page linked exclusively with `[stem](./stem.md)` has no
backlinks as far as the tool is concerned. Use a wikilink whenever you want
the connection to be discoverable from the other end; keep the markdown
form where you also want a clickable link on a rendered site.

The resolver (`resolve_slug`, `crates/hallouminate-domain/src/corpus/validate.rs`)
normalizes both sides: lowercase, forward slashes, `.md` stripped. A target
matches a page by full corpus-relative path *or* by bare filename stem, so
`[[guides/setup]]` and `[[setup]]` both reach `guides/setup.md`. `[[target|alias]]`
resolves on the target. Wikilinks inside fenced code blocks are ignored, so
you can write an example without minting a link.

Two failure shapes are worth designing around:

- **Ambiguous bare stems.** If two pages anywhere in the tree share a
  filename stem, a bare `[[stem]]` resolves to neither — the lint flags it
  and `backlinks` refuses to count it. Prefer globally unique file stems;
  when you can't, write the full path form.
- **Advisory, not blocking.** An unresolvable wikilink produces a warning
  in the `add_markdown` response and the write lands anyway. Nothing fails
  later, so nothing will remind you — read the warnings when you write.

## What belongs here vs `.cheese/`

| Where | Indexed as | Lifecycle | Use for |
|---|---|---|---|
| `.hallouminate/wiki/` | `repo:hallouminate:wiki` | durable across sessions | architecture, conventions, protocols, gotchas, "why this design not that one" notes |
| `.cheese/` | `cheese-local` | transient per-task reports | output of `/cook`, `/age`, `/press`, `/cure`; per-spec artifacts |

Rule of thumb: if a future LLM landing in this repo would benefit from
the note even with no context about the task that produced it, write
it to the wiki. If it only makes sense in the context of a specific
task, leave it in `.cheese/`.

## When to update — the post-land cadence

`AGENTS.md` at the repo root instructs every coding agent to refresh
this wiki **after a change lands on `main`**, but only when the change
altered durable knowledge — architecture, conventions, protocols, the
MCP tool surface, or a "why this design not that one" decision. Routine
bug fixes and transient per-task output stay out (see the table above).

Do the update through the MCP (`read_markdown` → `add_markdown` with
`overwrite: true`), not raw file edits, so the LanceDB index and the
ancestor `index.md` link lists stay in sync.

## The authoring loop

```text
1. list_tree                                 (see the existing shape)
2. ground "<topic adjacent search>"          (find related entries)
3. read_markdown index.md                    (confirm naming + style)
4. draft the new page (search frontmatter, H1, kebab-case slug, link siblings)
5. add_markdown { corpus: "repo:hallouminate:wiki",
                  path: "<slug>.md" or "<dir>/<slug>.md",
                  content: "<markdown>",
                  overwrite: false }
6. (the daemon rewrites ancestor index.md link lists for you)
```

For curated prose in `index.md` itself, manage it the same way:
`read_markdown` → edit → `add_markdown` with `overwrite: true`. The
auto-index only touches the marker block.

## Style

- Lead with the conclusion. Don't bury what the file is about under preamble.
- Cite files and line ranges by path: `crates/hallouminate-domain/src/corpus/walker.rs::root_is_gitignored`.
- Cite commits by SHA when behavior depends on history (e.g. `f5c5224` introduced gitignore-aware walking).
- Prefer concrete examples to abstract description.
- Keep entries short — a wiki page is not a tutorial. ~50-150 lines is the right band.

[^chunk-context]: https://github.com/paulnsorensen/hallouminate/issues/288#issuecomment-5067055988
[^frontmatter]: `crates/hallouminate-domain/src/corpus/frontmatter.rs` (`Frontmatter`, `lint_frontmatter`; `MAX_FLOW_OPENERS` makes a block with more than 256 `[` and `{` characters malformed)
[^authoring]: `plugins/hallouminate/skills/references/authoring.md` § Frontmatter
[^guides]: plugins/hallouminate/README.md:119-121; plugins/hallouminate/skills/references/evidence.md:3-19; plugins/hallouminate/skills/wiki-query/SKILL.md:8-10,40-43
[^evidence]: plugins/hallouminate/skills/wiki-audit/SKILL.md:11-52; site/src/content/docs/mcp.md:86-98
[^answer]: plugins/hallouminate/skills/wiki-audit/SKILL.md:54-103
[^interview]: plugins/hallouminate/skills/wiki-init/SKILL.md:90-97,135-141
[^draft]: plugins/hallouminate/skills/wiki-ingest/SKILL.md:239-265
[^goals]: plugins/hallouminate/skills/wiki-roadmap/SKILL.md:40-50
[^goal-format]: plugins/hallouminate/skills/wiki-roadmap/SKILL.md:26-33
[^goal-ingest]: plugins/hallouminate/skills/references/authoring.md:108-114; plugins/hallouminate/skills/wiki-ingest/SKILL.md:272-278

_Source: issue #288 contextual-retrieval research and PR #954 and the Hallouminate skill pack · Updated: 2027-01-01 · Supersedes: "a wiki page does not need `title`" · 2027-01-01_
