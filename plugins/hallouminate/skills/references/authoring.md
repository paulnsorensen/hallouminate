# Author wiki topics

Use the active checkout's absolute `cwd`, the selected single-root `corpus`
and corpus-relative paths. These rules do not authorize any reads or writes
beyond the calling skill's scope.

## Entry

Follow `wiki-conventions.md` where present. Keep one topic per file.
Open a new page with its frontmatter block (see **Frontmatter** below). For
a topic page, follow it with `# Title` matching the kebab-case filename
(`# Corpus walker` → `corpus-walker.md`). Lead with the conclusion. Prefer
concrete examples, roughly 50–150 lines, and H2/H3 sections for distinct
points. Never pad sparse facts.

Footnote non-obvious claims. Cite code as `path:line` text, never a link
or a copy. End with `_Source: <how we know this> · Updated: <date> · Supersedes: <if any>_`.
The full plugin includes an example in `../../templates/wiki-entry.md`
relative to the calling SKILL.md. These rules also work without the template.

For an external source page, use the source format in `wiki-ingest`
instead of the topic title and footer above. Keep the exact source title as
the H1, even when revising after a missed probe. Two sources titled
“Pricing” can have distinct slugs and the same H1.

Link only to in-corpus files or web URLs. For a local document outside the
corpus (including absolute, home and escaping paths), the lead must first
have permission to import it. Copy it with `add_markdown` (for example,
`sources/<slug>.md`) and link the corpus-relative copy. If it belongs in
another configured corpus, keep it there. Omit unresolved local links.
Never import private notes or memories.

### Frontmatter

Put these four Open Knowledge Format keys at the top of every new page,
also when `wiki-conventions.md` does not name them. Search uses `title`,
`description` and `tags` to find the page.

```markdown
---
type: Decision
title: "Page leases"
description: "A page lease expires after 30 seconds, so a crashed writer cannot block a page."
tags: ["mutex", "stale lock", "concurrency"]
---
# Page leases
```

- `title`: the same text as the H1. Keep the H1.
- `description`: one sentence that states the conclusion of the page, not
  its subject. The page text must support it. Stay under about 200
  characters: search keeps 280 for the title and description together.
- `tags`: three to six terms that a reader would search for and that the
  page text does not use, such as synonyms or symptoms. Put the best first.
  Search reads only the leading tags that fit in 120 characters.
- `type`: the one question that the page answers. Use one value from this
  list. If no other value fits, use `Concept`. Hallouminate ignores the key;
  other readers of the format require it.

  | `type` | The page answers |
  |---|---|
  | `Concept` | How does it work now? |
  | `Decision` | Why did we choose this? |
  | `Policy` | What must I always do? |
  | `Playbook` | What are the steps? |
  | `Gotcha` | What goes wrong, why, and what is the way around it? |
  | `Research` | What does the evidence say, and what is still open? |
  | `Reference` | What does an outside source say, or which facts do I look up? Use it for `sources/` pages. |
  | `Goal` | What do we want to be true? Use it for specs and roadmap goals. |

Always put `title`, `description` and each tag in double quotes, and escape
`"` and `\` inside them. YAML reads an unquoted tag such as `[SAML]` as a
list, and search drops it without a warning. Write each key once.

Optional lifecycle keys go in the same block:

- `status`: `draft`, `stable` or `deprecated`. An absent key means `stable`.
  Old pages can hold `reviewed` or `trusted`: search reads both as `stable`.
- `verified`: a list of checks of the page against its sources, each with
  `by` and `at`, such as `{ by: "human:ada", at: "2027-01-02" }`. `at` is a
  date or an RFC 3339 time; search ignores a check with any other value. Use
  `human:<id>` only if that person did the check, and `process:<name>` for
  an agent. Never invent a check. Old pages can hold `last_verified` instead.
- `owner`, `confidence` and `sources` keep their hallouminate values.

`wiki-conventions.md` and source pages get the four keys. An imported copy
gets them in its own block if it has one, never in a second block. Do not
add them to `index.md` or `log.md`: these are navigation and a journal,
which the format reserves, and they must not outrank topic pages.

## Route a claim

Use `ground` to locate candidates. Never route to `log.md`. Read the
matching section, not just its title or score. Never blend conflicting
claims: apply the caller's conflict policy first. Skip duplicates under
its deduplication rules. Merge new facts into the section that owns the
topic. Create a page only when no page covers it.

## Write

- **Existing page:** Call `read_markdown`, retain the exact original
  `content` for rollback, then call `backlinks`. Identify pages that rely
  on the assertion. Preserve compatible text and edit only the affected
  section and provenance. If the page has `title`, `description`, `tags` or
  `type`, keep those keys correct after the edit. Never add a key that the
  page lacks, also when you merge another page into it: the owner migrates
  old pages. Use `overwrite: true` for the revised page.
- **Roadmap goal:** In `roadmaps/<slug>/<goal>.md`, never change
  `## Intent` or `## Acceptance`, and never delete the page, without the
  owner's explicit approval of the exact new text. A conflict marker or an
  added criterion is also a change. A source, or a request to ingest it, is
  not approval. Show both sections as they would read, and ask. With no
  approval, or no user to ask, leave the whole goal file as it is and report
  the proposed change. Still write the other pages.
- **New page:** Record its path for rollback. Use `overwrite: false`.
- Call `add_markdown { cwd, corpus, path, content, overwrite }` and read
  the `warnings` in the result. A frontmatter warning means that search
  lost the block or a field: fix it and write the page again. A repeated
  key or a value that is not text gives no warning, so check for both
  yourself. The daemon reindexes the page and maintains ancestor
  `index.md` link lists. Never edit inside the `HALLOUMINATE:INDEX-START`
  and `HALLOUMINATE:INDEX-END` markers.
