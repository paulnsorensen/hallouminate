---
name: wiki-roadmap
description: Author or extend a wiki roadmap — .hallouminate/wiki/roadmaps/<slug>/ with an index.md plus one goal file per goal. Use when the user wants planning in the wiki — "create a roadmap", "add a roadmap", "add a goal to the roadmap", "plan the next milestone in the wiki", "/wiki-roadmap". Writes from the pack's roadmap templates (templates/roadmap/). Do NOT use to run a roadmap or to split a goal into tasks.
---

# wiki-roadmap — author roadmaps in the wiki

A roadmap states what you want to be true and how to verify it. Each goal is
an ordinary wiki page in Open Knowledge Format, so search and other readers
need no special rules for it.

Templates ship in this pack at `templates/roadmap/` (from this skill's base
directory: `../../templates/roadmap/`): `index.md` for the roadmap, `goal.md`
for each goal. Their skeletons are inlined below in case only the skill file
was copied to your harness.

## Layout

```text
.hallouminate/wiki/roadmaps/<roadmap-slug>/
├── index.md          # title, intro and the goal link list
├── <goal-a>.md       # one file per goal; the stem is the goal slug
└── <goal-b>.md
```

## Format

- `index.md` has no frontmatter. It opens with the H1.
- A goal file has the four keys from **Frontmatter** in
  [Author wiki topics](../references/authoring.md), relative to this SKILL.md,
  with `type: Goal`. `description` restates the Intent and adds no commitment.
- The path gives the roadmap slug and the goal slug. Do not repeat them in keys.
- A prerequisite is a Markdown link under `## Depends on`.

## Flow

1. **Resolve the slug.** Kebab-case directory name under
   `.hallouminate/wiki/roadmaps/`. Renaming the directory or a goal file
   later breaks links to it — pick names that last.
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
3. **Link the prerequisites.** Under `## Depends on`, link each sibling goal
   that must be done first. Delete the section if there is none.
4. **Write `index.md`** and the goal files from their templates. Make any needed
   copies and link to them before saving the goal.
5. **Verify.** Confirm no unfilled `<placeholder>` text survives and every
   prerequisite link opens a goal file. Prefer `add_markdown` for
   the writes (auto-reindex + ancestor link lists) — pass `cwd` as your own
   active checkout directory; otherwise run `hallouminate index`.

### index.md skeleton

```markdown
# <Roadmap Title>

<What this roadmap delivers, and roughly in what order.>

<!-- HALLOUMINATE:INDEX-START -->
<!-- HALLOUMINATE:INDEX-END -->
```

### goal skeleton

```markdown
---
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

## Depends on

- [<Title of a goal that must be done first>](./<other-goal-slug>.md)
```

If only this file was copied, `authoring.md` is not available. Then write
`type`, `title`, `description` and `tags` as the skeleton shows: `title` is
the same text as the H1, and `tags` holds three to six terms. Keep the
double quotes, and escape `"` and `\` inside them. When you edit an old goal
file, keep these keys correct if it has them, and do not add missing ones.
Leave its other keys as they are.

## Rules

- One goal per file. The file stem is the goal slug.
- Every link under `## Depends on` must name a sibling goal file.
- Acceptance criteria must be verifiable; vague goals execute vaguely.
- Local links in `Intent` and `Acceptance` must resolve inside the corpus.
  To link an outside document, copy it into the wiki (e.g. `sources/`) and
  use a corpus-local link. Follow the review rules above before copying or
  changing final wording. Web URLs and `path:line` citations pass through as text.
