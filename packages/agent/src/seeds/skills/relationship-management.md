---
# The body of the Relationship Management skill, including the
# shared direction, reverse-traversal and success-means-stop rules.
# The direction rule is included here as well as stated on
# `create_relationship`'s own `from_id`/`to_id` parameter descriptions
# (`local_agent/tools.rs`) — a deliberate duplication, not a drift risk left
# unguarded: `create_relationship` is whitelisted by BOTH this skill and
# Organization (`organization.md`), and Organization's
# own guidance does not restate it. A turn routed to Organization instead of
# here would see `create_relationship` with only the tool schema's copy of
# the rule, so the tool schema alone must already carry it — the same
# reachability argument the comments in `graph-editing.md` make for its
# id-provenance rules.
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c05
title: Relationship Management
# The prior wording ("Create connections between nodes,
# explore relationships, and traverse the knowledge graph")
# never used the verbs a user actually says for linking two
# things, so it lost Stage-2 retrieval outright on "point
# rebuild task at the decision it has to respect" — this
# skill's own score did not even reach the printed top-3
# against that query.
#
# Measured on the locked embedding model against that exact
# query plus the seeded control prompts for Node Creation,
# Graph Editing, Node Deletion, Schema Creation, and
# Organization: an earlier draft leaning on generic
# "link"/"connect"/"associate"/"relates to" vocabulary DID
# clear RETRIEVAL_TOP_K on the failing query, but that same
# generic vocabulary crowded Organization itself out of its
# own top-3 on "Add this note to my reading list collection"
# — reproducing this exact defect for a different skill,
# since Organization also whitelists create_relationship and
# its own description already uses "categorize"/"group",
# semantically adjacent to "associate"/"relate". Dropping the
# generic verbs and leading with "edge" plus the query's own
# "depends on"/"must respect"/"points at" phrasing clears the
# failing query (Relationship Management: unranked 6th at
# ~0.803 -> 2nd at ~0.837) without displacing Organization's
# own top-3 on its control prompt.
#
# That wording still never led a linking request said in a
# user's words: across the confusion matrix it was first on
# none of seven and unranked on three ("attach the contract to
# the Harbor Freight account": 9th at 0.604 behind Graph
# Editing's 0.672). Leading with the verbs themselves, aimed at
# "one record to another" where the earlier draft's were bare,
# puts it first on that request (0.719), on "connect the retro
# notes to the sprint they belong to" (9th at 0.720 -> first at
# 0.805) and on "link this invoice to the Acme account" (0.710
# -> 0.793), and Organization keeps its control prompt.
# Appending the same verbs to the "edge" sentence instead moved
# the first of those by 0.026 and changed no rank.
#
# "record an edge between two nodes" stays, beside the verbs. A
# request Stage 1 words that way ("record an edge between the
# rebuild task and the storage decision") leads with this skill
# by 0.001 with it, and with Graph Editing (0.895) without it,
# this skill outside the top three; the phrase moved to the end
# of the text did not restore it.
#
# The phrase has costs of its own against the wording without
# it: the lead on "connect the retro notes…" over Node Merge
# narrows from 0.025 to 0.004, on "attach the contract…" from
# 0.087 to 0.047, and "which tasks depend on the API
# migration?" falls from first (0.805) to third (0.783).
#
# Both sentences of the `not_for` are measured. Without the
# first, "start keeping tabs on who owes me money" pushes
# Schema Creation out of the window (this skill 0.827, Schema
# Creation 0.805). Without the second, this skill led "mark the
# outage report done" over Graph Editing by 0.002; with it
# Graph Editing leads by 0.032. The second sentence lowers
# three linking requests: "link this invoice to the Acme
# account" by 0.006 (still first), "point rebuild task at the
# decision it has to respect" by 0.024 (second to third, still
# in the window) and "this task depends on the API migration"
# by 0.020, which this skill does not win either way. Guarded in
# `tests/it/live_skill_retrieval_stability.rs` by
# `linking_requests_route_relationship_management`,
# `add_shaped_requests_for_another_skill_keep_their_leader` and
# `relationship_management_not_for_leaves_linking_scores_unchanged`.
#
# The last sentence of the `use_for` ("Ask which tasks or other
# records depend on, are blocked by or are linked to a given
# one.") is measured too; the scores below are those of the
# earlier sentence, "Show which records depend on or are linked
# to one.", and are kept as the evidence for having a sentence. Without it this
# skill loses the lead on "record an edge between the rebuild
# task and the storage decision" to Graph Editing (0.890 against
# 0.895) and on "connect the retro notes to the sprint they
# belong to" to Node Merge (0.799 against 0.801), and leaves the
# candidates of "which tasks depend on the API migration?".
use_for: >-
  Link, connect or attach one record to another, or record an edge between two
  nodes: say that a task or note depends on, is blocked by, belongs to, must
  respect, or points at another record. Ask which tasks or other records
  depend on, are blocked by or are linked to a given one.
tools:
  - create_relationship
  - delete_relationship
  - update_relationship
  - get_related_nodes
  - get_node
  - search_semantic
  - search_nodes
max_iterations: 3
not_for: Start keeping track of a kind of thing. Mark it done, resolved or paid.
role: tool
---
When linking nodes or exploring connections:

<!-- include: relationship-create -->

<!-- include: relationship-direction -->

<!-- include: relationship-reverse-traversal -->

<!-- include: relationship-find-before-link -->

SUCCESS: <!-- include: success-no-reverify -->
