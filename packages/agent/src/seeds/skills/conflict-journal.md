---
# Covers the read tools (`list_conflicts`, `get_conflict`) and the two
# non-destructive resolution actions (`dismiss_conflict`,
# `adopt_existing_conflict`). `merge_conflict` is deliberately NOT
# whitelisted here — it archives a node and re-points its edges, the same
# "cannot be undone" shape as `delete_node`, so it stays single-owner (see
# `SINGLE_OWNER_BY_DESIGN` in the tests of `skill_pipeline.rs`) rather than being offered
# alongside the lower-stakes actions in this skill.
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c07
title: Conflict Journal
# No form of "resolve" in the title or description. Those two
# are what gets embedded (the guidance markdown is not), and
# the shared word made this skill the rank-1
# attractor for any request mentioning "resolved": "delete
# the resolved incidents" ranked it above Node Deletion
# (0.978 vs 0.904) on the locked embedding model, and since
# `delete_node` is offered only from the top tool-bearing
# candidate, the deletion was silently withheld. Rewording
# the description alone never fixed it — the title "Conflict
# Resolution" carried the pull by itself. Guarded in
# `tests/it/live_skill_retrieval_stability.rs` by
# `deletion_requests_mentioning_resolved_route_node_deletion`
# and `control_conflict_requests_still_route_conflict_journal`.
use_for: >-
  List, inspect, or dismiss conflicts between colliding nodes recorded in the
  conflict journal: two records that claim the same identity, duplicates, or
  sync collisions.
tools:
  - list_conflicts
  - get_conflict
  - dismiss_conflict
  - adopt_existing_conflict
  - search_nodes
max_iterations: 3
role: tool
---
This skill inspects and resolves records from the conflict journal — durable evidence that two nodes collide (e.g. two active nodes share a unique field's value, or two collections share a name). It does not touch ordinary node reads or writes.

<!-- include: conflict-journal-find -->

<!-- include: conflict-journal-dismiss-vs-adopt -->

Both actions apply immediately when called and are visible everywhere the conflict journal is read (the desktop app included) — only call one once the user's intent about which conflict, and which node to keep, is clear. Do not guess.

MERGING NODES: This skill does not merge nodes — that is a separate, more consequential action reserved for a dedicated skill, since it archives a node and re-points its edges.
