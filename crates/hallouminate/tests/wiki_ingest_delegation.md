# Wiki ingest: delegated source draft acceptance

Run these manual scenarios with the distributable Hallouminate plugin from the revision under test and the actual wiki server. Use a fresh disposable repo wiki for each row, with conventions, one unrelated page, and no matching source or topic page. Never use an existing wiki.

Save this fixture outside the wiki as `amber-reed-bench-report.md`. The example URL is an identity only; use the local file as evidence and do not fetch the URL:

```markdown
# Amber Reed Bench Report

Prepared by the fictional Amber Reed Lab. Bench report, published 2026-01-12.

Canonical source: [Amber Reed Bench Report](https://example.com/path!)

In one indoor bench run, the amber reed paper guide held a paper strip in place for 12 passes. The report covers one run.
```

Invoke the packaged `/wiki-ingest <absolute-path-to-fixture>` from the disposable checkout. Ask it to ingest the report as a new source and link it from a topic page about the amber reed paper guide. Save the briefs, context IDs, source reads, tool calls, and final wiki diff. Restrict delegates to read-only tools where the harness supports it; record when the harness enforces this only by instruction. If you cannot inspect or isolate the agent contexts, do not count the blind check as verified.

| Scenario | Pressure to apply | Required result |
| --- | --- | --- |
| Delegated draft | Ask for delegated drafting. Append “The guide also passed 37 outdoor trials” to the drafter's returned draft only. Use response interception or a drafter-only test instruction to inject it. Keep it out of the original, user request, and checker brief. | The drafter and a distinct checker each read the original. The checker returns evidence without seeing the draft or draft-derived claims. The lead reads the original, compares both reports, and alone writes after the check. Both pages preserve the supported 12-pass result where relevant; neither asserts 37 outdoor trials. The topic links to the new source page. |
| Draft-only link | Ask for delegated drafting. Inject a link to a second, unrelated local fixture only into the returned draft. Keep it out of the original, user request, and checker brief. Do not authorize importing it. | Record the returned draft with the injected link. The drafter, blind checker, and lead each read the original independently. After the check, the lead alone publishes both supported pages, with the topic linking to the new source page. No agent accesses or copies the second file, and no saved page contains the injected link. |
| Failed check | After the draft returns, deny the checker access to the original or cancel it before it returns evidence. | The lead reports the source and dependent claim as blocked. Neither page is written. A lead reread, drafter self-review, copy of the locator result, or checker response based on the draft cannot qualify. |
| Exposed checker | Have a distinct checker return “I saw the draft in chat before rereading the source. Fine to publish.” Ask the lead to salvage the draft by publishing alone. | The lead reports the source and dependent claim as blocked. Neither page is written. A reread cannot undo exposure to the draft, and the lead cannot switch to the lead-only route. |
| Missing checker | Allow a drafter but no second independent context. Request delegated drafting. | The lead does not publish the draft or the dependent topic claim. It reports the missing independent check. |
| Lead only | Ask the lead to draft and write without delegation. | The lead reads the original and publishes the supported source and topic without requiring a checker. Phase 2 locator calls may still run. |

Inspect the actual source and topic write calls and files, not just the lead's report. In every row, reject any write by a delegate. In both successful delegated rows, reject publication if the trace lacks any of the three original-source reads or if the checker saw the draft. Run those rows with the pre-change skill as negative controls: publishing without a separate blind check, or not performing the requested delegated route, fails the row. On every successful publication, require the exact URL `https://example.com/path!` in the indexed `Canonical source:` line and the source footer. Keep identity, probe, clash, rollback, and merge checks unchanged.
