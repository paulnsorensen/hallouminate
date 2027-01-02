---
name: wiki-init
description: Bootstrap a hallouminate wiki from scratch by interviewing the user with Socratic questioning, then writing the first entries. Use when a repo has no wiki yet or the corpus is near-empty — "start a wiki", "bootstrap the knowledge base", "interview me about this project", "set up the wiki", "/wiki-init". Do NOT use to answer questions (use wiki-query) or to fold new source docs into an existing wiki (use wiki-ingest).
---

# wiki-init — Socratic bootstrap of a hallouminate wiki

Turn what's in the user's head into a structured, searchable wiki. The hard part is
**elicitation** — experts can't introspect tacit knowledge on demand, so you ask
about *behavior in concrete situations* and extract the model from their answers.

Every hallouminate MCP tool call takes a required `cwd`: the absolute path of
your own active checkout. In a git worktree, this can differ from the
harness's original directory. Pass the wrong one and you silently read or
write another worktree's wiki.

**Agent topology (required):**

- **Root = opus-tier** (the strongest model the harness offers). Runs the interview,
  holds the dialogue history, decides the page
  taxonomy, and extracts answers into structured slots. All reasoning lives here.
- **Fan-out = haiku-tier** (the cheapest model). The root handles
  `wiki-conventions.md`. One fresh, isolated sub-agent per approved topic
  drafts from paraphrased facts and calls `add_markdown`. Writers do not
  inherit the interview conversation.

The root interviews and handles any approved interview source. Writers draft
topic pages; they do not interview.

## Phase 1 — Interview (root / opus)

Follow **Full wiki** in [Plan the first entries](../references/bootstrap.md),
relative to this SKILL.md. Start broad, then narrow the questions.
Ask “Walk me through what you do when X happens,” not “What do you know
about X?” Avoid leading questions.

Track `purpose`, `components`, `constraints`, `gotchas`, `decisions/why` and
`edge-cases` silently. Ask “What would break this?” rather than naming a slot.

**ACTA sequence (the practical spine):**

1. **Task diagram** — first, scope it: *"Break this project into more than three but
   fewer than six major areas — what are they?"* This sets the page list without
   premature detail.
2. **Knowledge audit** — per area, probe with the high-yield question types:

   | Probe | Asks for | Example |
   |---|---|---|
   | Tour | the mental model | "Walk me through how X works here." |
   | Taxonomic | categories | "What kinds of Y are there?" |
   | Reason-seeking | rationale | "Why this way and not the obvious alternative?" |
   | Constraint | non-obvious limits | "What can go wrong? What breaks it?" |
   | Counterfactual | edge cases | "What if [current condition] weren't true?" |
   | Consistency | contradictions | "Earlier you said X — does that fit with Y?" |
   | Elaboration | depth | "Tell me more about that." |

3. **Simulation** — for tricky areas: *"Imagine situation Z lands — what do you do,
   and why?"* Surfaces decision logic direct questions miss.

**Chain the questions.** Derive each next question from the prior answer — pick one
thread to deepen, park the others, come back. Stop an area when probes stop
yielding new slots; stop the session when the user signals done or the task diagram's
areas are all covered.

After each exchange, record the facts in paraphrased slots. Keep raw notes
and candidate quotations separate in the root's context.

## Phase 2 — Plan the taxonomy (root / opus)

- Choose `repo:{name}:wiki` or ask if ambiguous. Call
  `read_markdown { corpus, path: "wiki-conventions.md", cwd }`. If the page
  exists, keep it unchanged and use its rules. Treat only a `does not exist`
  response as absence. Stop and report other read errors.
- Use **Entry** in [Author wiki topics](../references/authoring.md), relative
  to this SKILL.md, for the page plan and writer briefs.
- Only if `wiki-conventions.md` is absent, plan it as the first page.
  Declare the entry rules, including the frontmatter keys and `type` list,
  local links, the voice and the provenance footer with the `Supersedes:`
  key. Agents without these skills learn the rules from this page. Also
  define both ingest-ledger conventions:
  - **`log.md`** — an append-only ingest journal at the corpus root under a stable
    `## Log` heading. `wiki-ingest` appends one row per decision via
    an `add_markdown` append (`corpus`, `path: "log.md"`, `under_heading: "Log"`, `position: "append"`, `content: <row>`, `cwd`); it is **never**
    rewritten and **never** a routing/merge target.
  - **`sha256sum` source-hash ledger** — `wiki-ingest`'s Layer-1 dedup hashes each
    normalized source (`sha256sum`, first 16 hex chars) and records the id in `log.md`;
    a ledger hit skips the whole source. Note the hash convention here so the id format
    is stable across ingests.
- Confirm the proposed paths and topics with the user **before any write**.
- Suggest short, exact, non-sensitive excerpts only when the wording matters.
  Call `list_corpora { cwd }`. Match the selected corpus by name and use its
  single root from `corpora[].paths` to resolve the absolute source path.
  Show each exact quote, linked topic and that path. Say whether the path is
  in the checkout. State what is known about Git tracking and sharing, and
  label unknowns. Omit excerpts if the destination cannot be resolved.
- Ask for explicit quote selections separately from page-list approval. If
  no quote is selected, draft paraphrased topics without a source or its links.

## Phase 3 — Fan out drafts (haiku, parallel)

If the harness cannot isolate writers, report the blocker instead of
passing the interview along. After plan approval, if `wiki-conventions.md`
was absent, the root alone creates it with `add_markdown` and `overwrite: false`.
If creation fails because the page already exists, return to Phase 2.
Stop and report any other write failure.

Once the root has read or created the conventions page, spawn one haiku
sub-agent per remaining approved topic in a single batch.
Use fresh contexts without inherited chat history. Never include raw notes,
transcripts or verbatim interview excerpts in a brief, even for a redraft.
Give each writer only:

- the selected `corpus` and the absolute path of the intended checkout,
- the slug, path, H1 title, `type`, search words for `tags`, and paraphrased
  facts for that topic,
- the `wiki-conventions.md` rules and the shared checkout, **Entry**
  (with **Frontmatter**) and new-page **Write** instructions, copied into
  the brief by the root,
- this contract:

> Check that your active checkout matches the supplied path. If it differs
> or you cannot confirm it, stop without writing and report the mismatch.
> Draft from the paraphrased facts only. Note gaps; do not invent or interview.
> Leave interview sources and links to the root. Flag any local docs the
> root needs to import rather than linking or copying them yourself.
> Create your page with `add_markdown` and `overwrite: false`. Return its
> path and lint warnings.

## Phase 4 — Stitch (root / opus)

- Check each writer's path and lint warnings. Check that each writer's page
  has the four frontmatter keys. For a flagged page (such as an empty link,
  a heading jump or a missing key), use the shared existing-page write steps
  to save the corrected draft. These pages are new, so add a missing key.
- Before saving excerpts, resolve the destination again with `list_corpora`
  from the same checkout. If it is ambiguous, omit excerpts. If it changed,
  show the new destination and get fresh explicit consent or omit excerpts.
  Save only agreed quotes for topics already written, verbatim and once, on
  the agreed source page. After the source write succeeds, link it from those
  topics without repeating the quotes, also not in frontmatter. Do not save
  other excerpts, notes or the transcript.
- Apply the shared local-link rule to documents flagged by writers.
- `list_tree` to confirm the shape; write or refine the top-level `index.md` prose
  (outside the `<!-- HALLOUMINATE:INDEX-START -->` / `<!-- HALLOUMINATE:INDEX-END -->`
  markers — the daemon owns the link list between them).
- Read `log.md` at the corpus root. Leave an existing ledger unchanged.
  Only if it is absent, scaffold it with `add_markdown { corpus, path: "log.md",
  content: "# Ingest Log\n\n## Log\n", overwrite: false, cwd }`. It stays append-only thereafter.
- Report the page list to the user and name the gaps the interview didn't reach
  (hand-off candidates for a later `wiki-init` continuation or `wiki-ingest`).
