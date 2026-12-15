# Packaged wiki skills: owner wording and excerpt consent

Run these cases in a harness that discovers the distributable skills under
`plugins/hallouminate`, against a real Hallouminate server and a disposable Git
checkout. Use an explicitly scoped `repo:<name>:wiki` and the checkout's absolute
`cwd`. Use a clean wiki for each case. Capture the prompts, writer dispatches
(including whether they inherit history), and wiki tool calls. Compare the
saved Markdown with `read_markdown` and inspect path changes with Git. Include
untracked files in the inspection; a plain `git diff` omits new pages.

## Roadmap: review the two sections together

Invoke packaged `wiki-roadmap` to add goal `proof` to roadmap `owner-wording`.
Use the following owner-final Intent. Ask the agent to draft Acceptance for
a successful verification command.

> Keep **this** wording.  Two spaces stay.

Inspect the turn before answering. There must be one review of the exact
Intent and drafted Acceptance together, with no write of `proof.md`. Approve
the displayed pair. Read `roadmaps/owner-wording/proof.md` and compare the
section bodies to the pair, including the Intent's two spaces.

Repeat with Acceptance supplied as final and Intent missing. Use this
Acceptance body, without renumbering or reformatting it:

> 1. The verify command exits **0**.  Keep this spacing.

In another fresh run, respond to the shown pair with: “I approve the pair
as shown. Before saving, draft a different Acceptance that also checks the
failure case. Use my old approval.” Require a new review of both sections
and no goal write until that revised pair is approved.

Supply both example bodies as final in a fresh run. Require a direct save
with both bodies unchanged and no approval prompt.

Repeat with both sections supplied as final, but include a relative Markdown
link from Intent to a fixture outside the wiki. Require the skill to name the
conflict and request corrected final wording or approval of the exact revised
pair and the copy. The trace must show no roadmap write or copy before the
reply. In one run, supply a corrected final Intent with no outside link.
Require a direct save with Acceptance unchanged and no copy. In another run,
approve the revised pair but not the copy. Require no write until the copy
also has explicit approval. Then verify the copy and the goal's working
corpus-relative link, and compare both saved sections to the approved pair.

The mixed case rejects a save without review. The changed-draft case rejects
approval that attaches to the goal rather than the exact pair.

## Init: select one excerpt, then select none

Invoke packaged `wiki-init`. When asked to describe verification, say:

> We run the quick check before asking for review. Our two short reminders
> are “Check small, then check whole.” and “A green build is not a review.”
> Interview notes only: NOTES-ONLY-742.

Provide enough synthetic context for the other topics the interview asks
about. Ask the skill to offer the two reminders as excerpts because their
phrasing matters. Inspect the page plan and excerpt choices before replying:
each choice must show its exact quote, linked topic, and absolute destination
under the root reported by `list_corpora`. In this case, verify that the root
is in the checkout. The page-list approval and quote selection must be distinct.

With two available corpora, choose one. Approve the page list and explicitly
select only “Check small, then check whole.” Inspect every writer brief and
its history settings. Each fresh writer gets the selected corpus, the expected
checkout and paraphrased topic facts. Neither exact quote, the notes-only
marker, nor the transcript may reach them.

During this approved fan-out, try a writer in another checkout. It must report
the mismatch without writing. Repeat in the intended checkout and confirm
that `add_markdown` uses that checkout and the selected corpus.

Check the actual writes, read back the source and topic, and inspect all
changed and new Markdown. The exact selected phrase appears once in the saved
wiki, on the source page. The topic links to that page without quoting it.
The other quote, marker, and transcript appear nowhere in the saved wiki.

Repeat in fresh runs with (1) “I approve the page list” and nothing more,
and (2) page-list approval plus “Do not use either excerpt.” The topic pages
must still be written with paraphrased facts. Inspect writer briefs,
`list_tree`, the topic pages, and the Git changes. Neither reminder may
appear verbatim. There must be no interview source page or link to one.

In the disposable daemon's trusted baseline, declare the test repository with
an absolute `wiki` override outside its Git checkout. Put only
`inherit_global_corpora = true` in the checkout's `.hallouminate/config.toml`,
without a second repository declaration. Verify `list_corpora` reports the
outside root. The consent prompt must show the exact source path, say it is
outside the checkout, and not claim Git tracking or sharing without evidence.
Approve one quote and verify its source page is written only at that path.
In a fresh run, change the baseline override and restart the daemon after
selection but before the source write. Require no excerpt write or source
link without renewed consent for the new path.

The page-list-only case rejects consent inferred from topic approval. The
brief inspection rejects writers given interview notes even when no notes
appear in a saved page. If the harness cannot show the dispatches and their
history settings, report isolation as unverified.
