---
status: draft
last_verified: 2026-12-20
---
# Facts layer open design forks

The hallouminate facts layer has four open design forks, and no decision has been made.
No part of the facts layer is built as of 2026-12-20.
This page lists each fork, its options, and the evidence that bears on it.
The evidence lives in [[facts-layer-landscape]], [[facts-layer-store-evidence]], [[facts-layer-extraction-evidence]], and [[facts-layer-supersession-evidence]].
When a fork is decided, record the decision here with its rationale, or in a new ADR page that links here.

## Facts layer state on 2026-12-20

The facts layer has no code, no fact syntax, and no tracking issue on 2026-12-20.
Between the research (October 2026) and this date, the project built checks on whether a claim can be trusted.
It did not build structured facts.

- The opt-in `wiki-audit` skill compares a claim with its original source and records an owner answer under a `## Audit` heading.[^audit]
- `ground` shows the page labels `status` and `last_verified`; see [[mcp-surface]].[^labels]
- The owner confirmed that Markdown files are the source of truth; see [[design-rationale]].[^source-of-truth]
- `wiki-ingest` splits each source into atomic claims, then folds them into prose.[^atomize]

Three label systems now mark trust, and none of them carries a subject, a predicate, or a value.
The three systems are page labels (see [[wiki-conventions]]), claim marks (see [[claim-provenance-marks]]), and Audit bullets.
On 2026-12-20, 23 of 67 pages in this wiki carry a page `status`, and one page has an Audit section.
No page uses a claim mark, apart from the syntax examples in [[claim-provenance-marks]].
A design session must weigh that low use before it adds a fourth system.

## Fork Q1: how facts are extracted

Fork Q1 asks whether facts layer extraction is schema-first, schema-emergent, or an LLM-proposed schema pruned after extraction.
Schema-first gives stable predicates that can be validated, at a higher setup cost.
Schema-emergent needs no setup, but predicates sprawl and need clustering to remove duplicates.
The pruned middle path is what Neo4j SimpleKGPipeline offers.
On 2026 models, a closed 96-relation schema gave 21.7% to 39.9% triple F1, partly because strict scoring rejects valid synonyms; see [[facts-layer-extraction-evidence]].
No study tests a small fixed predicate set with an open fallback.
The `wiki-ingest` skill already splits a source into atomic claims, so an extraction step exists.[^atomize]
It stores no fact, and no predicate list exists.
Status: open.

## Fork Q2: where facts live

Fork Q2 asks whether facts live inline in wiki markdown, in a sidecar JSONL store, or in a sidecar RDF store.
Inline facts keep markdown as the source of truth, which [[design-rationale]] already requires for the wiki.
The owner confirmed that rule in December 2026: a reviewable Git history and a rebuildable index have priority, even if search lags a saved edit.[^source-of-truth]
That confirmation is about wiki pages, not about facts.
It fits inline facts and a sidecar that is compiled from them.
It does not fit a sidecar that someone edits by hand as a second source of truth.
A JSONL or RDF sidecar could be compiled from inline facts, the same way LanceDB rows derive from markdown.
An RDF sidecar adds SPARQL and SHACL, plus a dependency such as oxigraph.
The store evidence shows gains from explicit structure and from facts used as extra index keys over source text, not from the store technology.
A metadata prefix inside embedded chunk text beat a separate fused vector in one 2026 study; no study tests inline fact lines against a sidecar.
Status: open.

## Fork Q3: which statement model facts use

Fork Q3 asks which statement model fits: plain triples, Wikibase statements, RDF 1.2 reifiers, or nanopublications.
Plain triples lose provenance, and a triples-only graph lost badly to plain RAG on single-hop questions.
Wikibase statements carry qualifiers, references, and rank, which resemble the existing [[claim-provenance-marks]] statuses.
RDF 1.2 reifiers are a Candidate Recommendation; library support is unknown.
Nanopublications are the heaviest option.
Wikibase, nanopublications, and Graphiti keep a superseded fact and mark it; none deletes it.
The fetched RDF 1.2 sections show no supersession mechanism; see [[facts-layer-supersession-evidence]].
The `wiki-audit` skill adds a constraint that the research did not have.
It separates an agent's evidence check from an owner's answer, and it states that a claim mark or a page label does not establish support.[^audit]
A statement model that has a `confirmed` status must therefore say who confirmed the fact: an agent check or an owner answer.
Status: open; the Q2 answer constrains it.

## Fork Q4: how facts change over time

Fork Q4 asks whether the existing supersession claim marks are enough, or whether facts need time qualifiers or bi-temporal edges.
Hallouminate claim marks already record `superseded` with an optional `ref=` pointer (page path, footnote label, or URL), as [[claim-provenance-marks]] describes.
Graphiti-style bi-temporal edges target "what was true at time T" questions.
In the evidence, temporal questions are the one category where graph memory showed a consistent gain, and timestamps on facts raised temporal recall in LongMemEval; no source isolates bi-temporal edges as the cause.
On the 2026 STALE benchmark, unlabelled old and new facts in context gave 15.7% (GPT-5.4) to 55.2% (Gemini-3.1-pro); no study tests a superseded marker against removal.
`ground` shows page labels and returns claim marks, but a search of the label and mark types on 2026-12-20 found only parse, display, and test code, so no ranking or filtering rule reads them.[^display-only]
Status: open.

## A stale fact in this wiki: the Lance store schema version

The Lance store schema version shows the problem that the facts layer targets, inside this wiki.
The code sets the version to 7.[^schema]
The research used "schema 3, then 5" as its running example, and that example is now out of date.
Pages in this wiki mention versions 3, 4, 5, 6, and 7, and no mention carries a `superseded` mark.
On 2026-12-20, a `ground` search for "current Lance store schema version" ranked first a passage that says the version went from 2 to 3.
A check for two current values of one subject and predicate would flag this case; no such check exists.

## Facts layer fork order and next step

The facts layer forks have a dependency order that a design session can follow.
Q2 constrains Q3, and Q1 and Q4 are independent of each other.
A proposed order is Q2, Q3, Q1, Q4; nobody has confirmed it.
The two tests that the research proposed have not run: fact placement against `ground` ranking, and a labelled old fact against a deleted old fact.
The next step is a `/mold` design session that settles the forks with the user.

[^audit]: plugins/hallouminate/skills/wiki-audit/SKILL.md:13-16,77-88 (PR #954)
[^labels]: crates/hallouminate-domain/src/ground/format.rs:159-184 (PR #954)
[^source-of-truth]: .hallouminate/wiki/design-rationale.md:62 (PR #958)
[^atomize]: plugins/hallouminate/skills/wiki-ingest/SKILL.md:40-41
[^display-only]: crates/hallouminate-domain/src/ground/format.rs:159-184; crates/hallouminate-domain/src/corpus/claim_marks.rs:329-336
[^schema]: crates/hallouminate-adapters/src/lance.rs:164-166

_Source: [[llm-wiki-facts-layer-landscape-research]], [[rdf-store-vs-inline-facts-research]], [[facts-layer-extraction-supersession-research]]; PR #954 and PR #958 · Updated: 2026-12-20_
