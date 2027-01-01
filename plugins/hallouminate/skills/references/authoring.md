# Author wiki topics

Use the active checkout's absolute `cwd`, the selected single-root `corpus`
and corpus-relative paths. These rules do not authorize any reads or writes
beyond the calling skill's scope.

## Entry

Follow `wiki-conventions.md` where present. Keep one topic per file.
For a topic page, start after any lifecycle frontmatter with `# Title`
matching the kebab-case filename (`# Corpus walker` → `corpus-walker.md`).
Lead with the conclusion. Prefer concrete examples, roughly 50–150 lines,
and H2/H3 sections for distinct points. Never pad sparse facts.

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
  section and provenance. Use `overwrite: true` for the revised page.
- **New page:** Record its path for rollback. Use `overwrite: false`.
- Call `add_markdown { cwd, corpus, path, content, overwrite }` and check
  lint warnings. The daemon reindexes the page and maintains ancestor
  `index.md` link lists. Never edit inside the `HALLOUMINATE:INDEX-START`
  and `HALLOUMINATE:INDEX-END` markers.
