---
status: deprecated
last_verified: 2026-12-23
confidence: high
sources:
  - https://github.com/paulnsorensen/hallouminate/issues/387
---
# ADR: Supervisor restart ladder

The supervisor restart ladder no longer exists. [[daemon-failure-handling]]
describes the current design.

From #407, #408, and #409 the daemon used a two-threshold `Ladder<A>` for
useless reindexes and for crash loops, and it checked a heartbeat for each
task. ADR daemon-rework-007 removed all three, because the ladder actions
changed nothing and the heartbeats stopped healthy daemons.[^adr]

[^adr]: `docs/adr/daemon-rework-007.md`

_Source: issue #387 · Updated: 2026-12-23 · Superseded by: daemon-failure-handling_
