---
kind: goal
slug: <goal-slug>        # must equal this file's stem
roadmap: <roadmap-slug>  # the parent directory's name
created: <YYYY-MM-DD>    # stamp once at authoring — it keys the goal's milknado wiki_ref
prereqs: []              # sibling goal slugs that must land first, e.g. [schema-v2]
type: Goal               # this and the next three keys are for search; milknado ignores them
title: "<Goal title>"    # same text as the H1
description: "<One sentence: what is true when this goal is done.>"
tags: ["<search term that the text does not use>", "<synonym>", "<symptom>"]
---
# <Goal title>

## Intent

<Why this goal exists and what done looks like. Human-owned prose — milknado
reads it but never rewrites it.>

## Acceptance

- <verifiable criterion>
- <verifiable criterion>

<!-- Do not add an Outcome section or harvest markers here:
     `milknado roadmap export` appends and owns them. -->
