---
# The body of the Node Merge skill, including the shared
# success-means-stop rule.
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c08
title: Node Merge
# `merge_conflict` is destructive (archives the loser node,
# re-points its edges) the same way delete_node is, so this
# skill is single-owner by the same ADR-038 reasoning
# (`SINGLE_OWNER_BY_DESIGN` in the tests of `skill_pipeline.rs`) rather
# than being folded into Conflict Journal's lower-stakes
# whitelist.
use_for: >-
  Merge two nodes that both represent the same real thing into one, combining
  their data and archiving the loser. Use when the user wants two duplicate or
  colliding records combined into a single record.
tools:
  - merge_conflict
  - dismiss_conflict
  - adopt_existing_conflict
  - get_conflict
  - get_node
  - search_nodes
max_iterations: 3
role: tool
---
<!-- include: node-merge-not-always -->

When merging two nodes:

<!-- include: node-merge-steps -->

SUCCESS: <!-- include: success-no-reverify -->
