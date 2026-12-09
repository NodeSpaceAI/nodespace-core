---
# The body includes shared interaction rules from
# [`crate::skill_rules`] (find-then-act, ambiguity clarification,
# dedicated task-status verb, success-means-stop).
#
# The allowed-values / id-provenance rules are stated in prose there
# as well as on `update_node`'s own schema (`local_agent/tools.rs`) — not a
# duplication ADR-064 forbids, because this text is procedure (WHEN to
# treat a description as already-resolved vs. needing `resolve_query`),
# not argument shape. The two invoice worked examples formerly here are
# deleted outright rather than reworded: no case exercising this skill
# needs a worked clarification example, and a business-domain one taught
# nothing this text's own principle didn't already state.
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c04
title: Graph Editing
# Names the completion states users actually say ("mark it
# resolved", "mark it paid"). The prior wording ("Modify
# existing nodes... update content, properties, titles, and
# metadata") missed the top-3 for 5 of 7 such requests on the
# locked embedding model, while the conflict skill (then
# titled "Conflict Resolution") won them on the shared word
# "resolve" and left no write tool on Stage 2's surface. Now
# in the top-3 for all 7.
#
# Kept narrow on purpose. A broader draft listing "closed" and
# "paid" as nouns ("the invoice is paid, the ticket is closed")
# outranked Node Deletion on "remove the closed tickets",
# silently withholding delete_node; "keep it" / "stay" is what
# holds deletion requests on Node Deletion. Guarded in
# `tests/it/live_skill_retrieval_stability.rs` by
# `completion_state_updates_route_graph_editing`,
# `control_conflict_requests_still_route_conflict_journal`,
# and `control_deletion_requests_are_not_outranked_by_graph_editing`.
use_for: >-
  Update a record that already exists and keep it: mark it resolved, done, or
  paid, or set or change one of its fields, status, title, or content. Use
  when the user wants an existing item to stay but move to a new state. For
  tasks, use update_task_status to change status.
# `create_node` is whitelisted here as the mirror of
# `update_node` on Node Creation: "record this" and "change
# that" are the same user intent inflected two ways, and either
# skill can win retrieval on either phrasing. Pairing them means
# whichever one places, the turn can still write. See
# `no_write_tool_is_reachable_from_only_one_skill`.
#
# `create_relationship` is here for the same reason as on the skill it
# is paired with: the refusal of a relationship given as a field names it.
tools:
  - update_node
  - update_task_status
  - create_node
  - create_relationship
  - get_node
  - search_nodes
  - search_semantic
  - resolve_query
  - route_clarify
max_iterations: 3
# "remove the resolved tickets" still out-ranked Node Deletion
# (0.855 vs 0.841) on "mark it resolved": the two requests
# differ only in the verb, which the embedding barely weights.
# No description wording separates them — every variant that
# lowered this skill on the deletion request lowered it by
# the same amount on "mark incident resolved", leaving that
# completion-state guard 0.003 from falling out of the top 3.
#
# A `not_for` is scored against the query separately and
# costs this skill only on requests closer to it than to the
# `use_for` (`skill_ops::not_for_penalized_score`). This
# one puts Node Deletion first on "remove the resolved
# tickets" by +0.047 and leaves every completion-state score
# unchanged. Its one measured cost: "remove the due date from
# the launch task" (a field, not a record) loses 0.009 and
# stays in the top 3.
#
# Wording is measured, not intuitive. Two longer drafts ("…or
# get rid of records so they no longer exist", "Delete or
# remove records.") also lowered "mark the outage report done"
# or "record that we decided to use Postgres" by 0.02–0.035;
# bare verbs aimed at "them" lowered nothing but deletions.
# Guarded in `tests/it/live_skill_retrieval_stability.rs` by
# `remove_requests_mentioning_a_state_route_node_deletion`,
# `removing_a_field_still_reaches_graph_editing`, and
# `graph_editing_not_for_leaves_completion_state_scores_unchanged`.
not_for: Remove them, delete them, get rid of them, purge them.
role: tool
---
<!-- include: graph-editing-existing-or-new -->

When updating an existing node:

<!-- include: graph-editing-call-now -->

FIND THEN UPDATE: <!-- include: find-then-act --> <!-- include: graph-editing-update-call -->

ALREADY IN THIS CONVERSATION: an indirect reference like "the auth one", "that one", or "the 2400 one" can still name a record already returned by a prior tool result in this conversation — match the description against those records and use that record's id, matching on what the description says, not on which record was discussed last. Never ask the user to supply an id that's already in the conversation.

<!-- include: graph-editing-indirect-reference -->

<!-- include: graph-editing-carry-the-change -->

<!-- include: ambiguity-clarify -->

<!-- include: task-status-dedicated-verb -->

<!-- include: graph-editing-content-vs-fields -->

SUCCESS: <!-- include: success-no-reverify -->
