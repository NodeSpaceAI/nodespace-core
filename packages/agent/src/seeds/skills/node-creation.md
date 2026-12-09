---
# The body includes the shared named-record rule, so an agent
# outside the app reads the same rule in its own vocabulary.
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c02
title: Node Creation
use_for: >-
  Create new nodes, records, entries, or instances of any type — tasks, text
  notes, or custom types like Spec, ADR, Ticket. Use when user wants to add,
  create, or insert a new item, record, entry, or example of an existing type.
# `update_node` is whitelisted here as well as on Graph
# Editing — deliberately, to remove a single point of failure
# rather than because this skill is about editing.
#
# Every write tool in this seed set except `create_relationship`
# was reachable from exactly ONE skill, while read tools sat in
# six or seven. With RETRIEVAL_TOP_K = 3, that makes a write
# tool's availability a lottery: if its sole owner misses the
# window, the tool does not exist for that turn and the model
# cannot call it however well it reasons.
#
# Measured on the locked model, 6 reps of the same seeded chain
# on a warm index: the write turn failed 3 times, every failure
# being a turn where Graph Editing placed 4th or worse and no
# other candidate carried `update_node`. The two outcomes were
# exactly:
#   pass: Node Creation, Node Deletion, Graph Editing
#   fail: Schema Creation, Node Deletion, Research & Search
# Node Creation is present on the passing shape and is the
# nearest neighbour of an update request in embedding space
# ("add a record" and "change that record" are one user intent
# expressed two ways), so it is the natural second home.
#
# Blast radius is UNCHANGED, not merely bounded: this skill
# already whitelisted `create_node`, so `skill_is_mutating` was
# already true for it and `score_bar_for` already returned
# MUTATING. Adding another mutating tool moves nothing. The
# destructive rung is untouched either way —
# `stage2_permitted_names` admits destructive tools only from
# the retrieval winner, and neither added tool is destructive.
# `route_clarify` is here so this skill can hand an
# already-exists collision back to the user rather than
# resolving it by guessing. Without it, the guidance below
# ("ask which they meant") would name a tool the turn cannot
# reach, and the model's only options are to create a
# duplicate or to refuse in prose — measured: a request to add a
# named record to a list, with that record already in the graph
# and rendered in MENTIONED ENTITIES, produced `create_node` and
# a silent duplicate on 3 of 3 reps.
#
# `create_relationship` is here because `create_node` and `update_node`
# refuse a relationship given as a field (a task's `assignee`) and tell
# the caller to make the edge with it.
tools:
  - create_node
  - update_node
  - update_task_status
  - create_relationship
  - search_semantic
  - search_nodes
  - get_node
  - route_clarify
max_iterations: 3
role: tool
---
<!-- include: node-creation-new-or-existing -->

<!-- include: named-record-resolution -->

<!-- include: node-creation-steps -->
