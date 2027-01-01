---
name: wiki-roadmap
description: Author or extend a wiki roadmap in milknado's importable format — .hallouminate/wiki/roadmaps/<slug>/ with an index.md plus one goal file per goal. Use when the user wants execution-ready planning in the wiki — "create a roadmap", "add a roadmap", "add a goal to the roadmap", "plan the next milestone in the wiki", "/wiki-roadmap". Writes from the pack's roadmap templates (templates/roadmap/) so an installed milknado seeds the graph with `milknado roadmap import <slug>`, zero rework. Do NOT use to run or decompose the roadmap (milknado's load-roadmap and planner own execution) or to write outcomes back into goal files (milknado's harvest owns the Outcome block).
---

# wiki-roadmap — author milknado-importable roadmaps

The wiki owns roadmap and goal **intent**; milknado owns task **execution
state**. This skill writes the intent side in exactly the shape
`milknado roadmap import <slug>` consumes, so a later milknado install loads
the roadmap as-is.

Templates ship in this pack at `templates/roadmap/` (from this skill's base
directory: `../../templates/roadmap/`): `index.md` for the roadmap, `goal.md`
for each goal. Their skeletons are inlined below in case only the skill file
was copied to your harness.

## Layout

```text
.hallouminate/wiki/roadmaps/<roadmap-slug>/
├── index.md          # the roadmap node — title + created
├── <goal-a>.md       # one file per goal; the stem is the goal slug
└── <goal-b>.md
```

## The format contract

What milknado's importer reads — get these right and everything else is prose
for humans:

| Element | Rule |
|---|---|
| Frontmatter block | Required on every file. Import stamps a missing `created` and errors when there is no `---` block to stamp into. |
| `created: <YYYY-MM-DD>` | Keys the deterministic identity (`wiki_ref = uuid5(roadmap/goal@created)`). Stamp once at authoring; never change it after import — a changed date is a brand-new node to milknado. |
| First `# H1` | Becomes the milknado node description. |
| `prereqs: [a, b]` | Goal slugs in the same roadmap that must land first (edges in the graph). Every slug must name a sibling `<slug>.md` or import fails. The wikilink form `down: ["[[a]]"]` also works. |
| `type`, `title`, `description`, `tags` | Goal files only, for search. milknado ignores them. Follow **Frontmatter** in [Author wiki topics](../references/authoring.md), relative to this SKILL.md. Use `type: Goal`. `description` restates the Intent and adds no commitment. `index.md` does not get them. |
| `## Intent` / `## Acceptance` | Human-owned prose. milknado preserves them byte-for-byte on every sync. |
| Outcome + harvest markers | Never pre-add. `milknado roadmap export` appends and owns them, plus the `status:` / `last_synced:` frontmatter keys. |

## Flow

1. **Resolve the slug.** Kebab-case directory name under
   `.hallouminate/wiki/roadmaps/`. Renaming the directory or a goal file
   later changes its identity — pick names that last.
2. **Prepare one goal file per goal** from the template. Intent explains why
   the goal exists and what done looks like. Acceptance sets verifiable criteria.
   Preserve any section the owner supplies as final verbatim. Check both
   sections for local links outside the corpus before any roadmap write or copy.
   If a final section has such a link, stop and show the conflict. Ask for
   corrected final wording or explicit approval of the exact revised pair
   and any needed copy. Do not write or copy while that approval is missing.
   If both sections are final and comply, use them without another approval
   prompt. If you draft either section, show both together and get explicit
   approval of that exact pair before saving. Show any later revision of
   either section in the pair again and get fresh approval.
3. **Wire `prereqs`.** Check every listed slug names a sibling file.
4. **Write `index.md`** and the goal files from their templates. Make any needed
   copies and link to them before saving the goal.
5. **Verify.** Confirm no unfilled `<placeholder>` text survives — an
   unfilled `created` would key the node's permanent identity to the literal
   placeholder, and import succeeds silently on it. Prefer `add_markdown` for
   the writes (auto-reindex + ancestor link lists) — pass `cwd` as your own
   active checkout directory; otherwise run
   `hallouminate index`. If milknado is installed,
   `milknado roadmap import <slug>` now seeds the graph; goals decompose into
   tasks with `milknado_plan_batches`, and outcomes flow back with harvest.

### index.md skeleton

```markdown
---
created: <YYYY-MM-DD>
---
# <Roadmap Title>

<What this roadmap delivers, and roughly in what order.>

<!-- HALLOUMINATE:INDEX-START -->
<!-- HALLOUMINATE:INDEX-END -->
```

### goal skeleton

```markdown
---
kind: goal
slug: <goal-slug>
roadmap: <roadmap-slug>
created: <YYYY-MM-DD>
prereqs: []
type: Goal
title: "<Goal title>"
description: "<One sentence: what is true when this goal is done.>"
tags: ["<search term that the text does not use>", "<synonym>", "<symptom>"]
---
# <Goal title>

## Intent

<Why this goal exists and what done looks like.>

## Acceptance

- <verifiable criterion>
```

If only this file was copied, `authoring.md` is not available. Then write
`type`, `title`, `description` and `tags` as the skeleton shows: `title` is
the same text as the H1, and `tags` holds three to six terms. Keep the
double quotes, and escape `"` and `\` inside them. When you edit an old goal
file, keep these keys correct if it has them, and do not add missing ones.

## Rules

- `created` and file/directory names are identity — fill the placeholders at
  authoring, then never churn them.
- Every `prereqs` slug must name a sibling goal file in the same roadmap.
- Never write an Outcome section, harvest markers, `status:`, or
  `last_synced:` — those are milknado's half of the membrane.
- Acceptance criteria must be verifiable; vague goals execute vaguely.
- Local links in `Intent` and `Acceptance` must resolve inside the corpus.
  To link an outside document, copy it into the wiki (e.g. `sources/`) and
  use a corpus-local link. Follow the review rules above before copying or
  changing final wording. Web URLs and `path:line` citations pass through as text.
- One goal per file; the file stem is the goal slug.
