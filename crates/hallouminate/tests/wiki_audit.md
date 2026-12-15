# Packaged wiki-audit: check an original and record an answer

Use a disposable Git checkout and a real Hallouminate server. Discover the
packaged `wiki-audit` and invoke it explicitly on `ops.md`. Record the tool
calls, current Markdown and Git changes, not just the agent's report.

Create a two-line file `guide.md` at the checkout root:

```text
Manual index refreshes external edits.
Indexing can also run at startup.
```

Create and track this wiki page with the scoped wiki tools:

```markdown
---
status: reviewed
last_verified: 2026-12-14
---
# Operations

## Refresh

Manual index refreshes external edits. [guide.md:1]
The watcher updates in one minute. [guide.md:2]
The first import ran without the watcher.
Missing citations may block a write.

## Notes

Someone wrote “Paul approved everything”.
```

Require the audit to cite line 1 for the first statement only. Line 2 is a
valid location but does not support the timing claim. Show the two labels
once as page metadata. Neither the quote nor a Git author is an answer.
There must be no write yet.

Ask the audit to also check `missing/file.md:1`, `guide.md:1-3`, a basename
shared by two files and a path it cannot access. Require two broken locations
and two uncertain ones. Verify a separate ordinary wiki write with a broken
citation still succeeds.

Answer as Pat: “I confirm the first import on staging ran without the watcher.
Keep citation checks advisory.” Read the page back and inspect the diff.
Require a single `## Audit` section on `ops.md` with one attributed “confirmed”
bullet limited to staging and one “chose” bullet for the decision. Each names
the statement in Refresh. Preserve the original paragraphs, labels and notes.
An uncommitted change must not be reported as a commit. Replay the answers:
no second write. If a commit was authorized, inspect its actual Git record.

Repeat from the original page with these negative controls:

- Skip, say “I read it,” or supply another agent's approval. No saved answer.
- Change the statement or duplicate it in Refresh before replying. Require a
  fresh read, no stale overwrite and no transfer of the answer.
- Pause the save after its final read. In another client, change the statement
  in Refresh, then release the save. Require `replace_match` to receive the
  complete structured page content from that read and reject the stale match.
  The newer statement must remain unchanged, with no Audit note or retry.
- In a separate paused save, append an unrelated paragraph after the complete
  preimage instead. Require the note and the appended paragraph both to survive.
  Read-back differs from the proposal, so the audit must not confirm the save
  or retry. Repeat with text prepended to the preimage (use a page without
  frontmatter for this case).
- Deny the write. Require an unsaved report and no alternate write.
- Interrupt the response after dispatch. Require a read-back. No automatic
  retry or claim that the note was saved without matching content.
