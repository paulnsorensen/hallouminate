# AGENTS.md

Project-specific guidance for coding agents working in `hallouminate`.

## Local verification

Run only tests that exercise the changed code. For bug fixes, show the
focused test failing before the fix and passing after it. Skip local
checks for prose-only changes.

Leave the full suite and repository-wide checks to CI. Do not run
`just verify` without arguments, `just ci`, or `just llm` locally unless
explicitly requested. Keep mandatory hooks enabled.

Route focused Cargo checks through the verification lease, for example
`just verify cargo test -p hallouminate --test it verification_gate`.

Never launch raw compiler/linker-heavy Cargo gates concurrently in this
repository or its linked worktrees. Nested reviewers must wait for the active
lease, or reuse a matching successful record from
`$(git rev-parse --git-common-dir)/hallouminate-verify.jsonl`; matching means
the command digest, HEAD, and state digest agree and the finish status is zero.
`cargo fmt` checks and read-only review may run outside the lease.

This repository lease prevents same-project duplication only. Host-wide
admission control and cgroups or equivalent resource isolation are the
execution environment's responsibility.

## Agent command hygiene

Run each compiler-heavy Cargo command as `just verify cargo ...` (see above).
Raw `cargo build`, `cargo test`, and `cargo clippy` are never correct here.
Read and search repository files with harness code-intelligence or file tools.
Do not use shell readers such as `grep`, `cat`, `tail`, `sed`, or `awk` for this.
Use absolute paths in shell commands. Do not use `cd`.
Issue independent tool calls together in one turn.
When you brief a sub-agent, repeat the Cargo and file-reading rules in the brief.

## Fuzzing

`fuzz/` holds cargo-fuzz targets in their own workspace on a pinned nightly.
`just fuzz-build` builds them under the verification lease, and `just fuzz
<target> <seconds>` fuzzes one target. See `fuzz/README.md` for crash
reproduction and nightly bumps.

## Changelog entry on each user-facing PR

A release needs a filled `## [Unreleased]` section in `CHANGELOG.md`. Write
the entry in the PR that makes the change, not at release time.

- A PR whose title type is `feat`, `fix`, or `perf`, or that has a breaking
  `!`, adds at least one bullet under `## [Unreleased]`.
- Put the bullet in the matching subsection: `Added`, `Changed`, `Fixed`,
  `Security`, or `Upgrade notes`. Create the subsection when it is missing.
- Write one short line in the form `Area: what changed for the user`, like
  the released sections below it.
- A breaking change also adds an `Upgrade notes` bullet.
- Other types (`chore`, `docs`, `ci`, `test`, `refactor`, `build`) need no
  entry. For a `feat`, `fix`, or `perf` PR with no user-facing effect, add
  the `no-changelog` label.

The `changelog` workflow (`.github/workflows/changelog.yml`) enforces this
rule with `scripts/check_changelog.py`. Bot PRs skip it; the release condenses
dependency bumps into `Changed`.

## Keep the wiki current after each land

This repo dogfoods its own wiki at `.hallouminate/wiki/` (corpus
`repo:hallouminate:wiki`). After a change lands on `main`, refresh the
wiki **if the change altered durable knowledge** — architecture,
conventions, protocols, the MCP tool surface, or a "why this design not
that one" decision. Routine bug fixes and transient per-task output do
not belong in the wiki; that's what `.cheese/` is for.

Use the hallouminate MCP tools, not raw file edits, so the LanceDB
index and the ancestor `index.md` link lists stay in sync:

1. `list_tree` / `ground "<topic>"` — find the page that should change.
2. `read_markdown` — read current content before clobbering.
3. `add_markdown { overwrite: true }` — write the update (the daemon
   rewrites ancestor `index.md` link lists for you).

Follow `.hallouminate/wiki/wiki-conventions.md` for slug, H1, and
one-topic-per-file rules.

## Local Rust skills

Three skills live under `.agents/skills/`. Apply them when working in Rust:

- **`rust-style`** — coding style. Apply automatically whenever you write
  or modify any Rust code: `for` loops over iterator chains, `let ... else`
  for early returns, variable shadowing over renaming, newtypes over bare
  strings, enums over `bool` params, explicit/exhaustive matching (no `_`
  wildcards, no `matches!`), explicit destructuring, and minimal comments.
- **`rustdoc`** — doc-comment conventions (RFC 1574). Apply when writing
  `///` doc comments on public items: summary sentences, the standard
  section headings (`# Examples`, `# Panics`, `# Errors`, `# Safety`),
  type references, and examples.
- **`rust-analyzer-ssr`** — structural search and replace. Use when making
  the same AST-level change across many call sites (API migrations, UFCS
  ↔ method calls, struct-literal ↔ constructor), where a semantic,
  type-aware transform beats text find-and-replace.

## Wiki skills (for hallouminate users)

The skills under `plugins/hallouminate/skills/` form the distributable plugin
pack and drive the wiki lifecycle through the hallouminate MCP tools. Core
query and authoring workflows use strong reasoning roots with focused fan-out.

- **`wiki-init`** — bootstrap an empty wiki by interviewing the user with
  Socratic, behavior-first questioning (ACTA: task diagram → knowledge audit
  → simulation), then fans out haiku drafters to write one-topic-per-file
  entries via `add_markdown`.
- **`wiki-query`** — answer a question strictly from the wiki, every claim
  carrying a `path:line` citation. Haiku sub-agents fan out one `ground`
  search per sub-question; the opus root synthesizes and verifies citations.
- **`wiki-ingest`** — fold new sources/facts into an existing wiki: route to
  the page each claim extends, merge, create-new only when novel, and never
  blend contradictions. Lightweight locators use `ground`; the root decides
  and writes.
- **`wiki-harvest-memory`** — explicit invocation only. Curate durable,
  repository-specific facts from local Claude Code or Codex memories, require
  a redacted user review before writing, and verify the result through
  `ground`.
