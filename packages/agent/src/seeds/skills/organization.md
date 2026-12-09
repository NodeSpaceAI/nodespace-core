---
# The body of the Organization skill, including the shared
# find-then-act, collection-at-create-time, and success-means-stop rules.
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c0b
title: Organization
# The earlier wording named only "add to a collection,
# categorize, or group", and lost the other ways the request
# is said: "file these under the Q3 folder" ranked it 10th
# (0.737, Bulk Import leading at 0.833) and "move the recipe
# notes into the Cooking collection" 3rd (0.790, behind Node
# Creation's 0.821). Naming folders, filing and moving puts it
# first on both (0.834 and 0.840).
#
# Both sentences of the `not_for` are measured. Without the
# first, the new wording took "start keeping tabs on who owes
# me money" from Schema Creation; without the second it led
# two raw questions ("explain how the frontend persistence
# layer works": 0.774 over Research & Search's 0.761). A
# version nearer the old sentence shape ("…file under a
# folder, move into a collection, categorize, or group nodes")
# dropped the skill out of the window on "Add this note to my
# reading list collection". The `not_for` costs it 0.048 on
# "categorize these receipts as business expenses" (0.821 to
# 0.772, still first) and 0.024 on that reading-list request
# (0.833 to 0.809, still in the window). Guarded in
# `tests/it/live_skill_retrieval_stability.rs` by
# `filing_requests_route_organization`,
# `control_prompt_still_routes_organization_every_rep` and
# `organization_not_for_leaves_filing_scores_unchanged`.
use_for: >-
  Organize nodes into collections, folders and categories: file them under
  one, move them into it, add them to a collection, categorize, or group them.
# `update_node` and `create_node` are here because the shared rules
# tell the model to call them: add an existing node to a collection
# with `update_node` and the collection path, and pass the collection
# to `create_node` when creating. The turn refuses a call to a tool it
# did not offer, so a whitelist without them left both instructions
# unreachable when this skill led retrieval.
#
# Blast radius is unchanged: `create_relationship` already makes this
# skill mutating, so `score_bar_for` returns the same bar, and neither
# added tool is destructive.
tools:
  - create_relationship
  - delete_relationship
  - get_node
  - search_semantic
  - search_nodes
  - update_node
  - create_node
max_iterations: 3
not_for: Start keeping track of a kind of thing. Explain how something works.
role: tool
---
When organizing nodes into collections or categories:

<!-- include: collection-at-create-time -->

FIND THE NODE: <!-- include: find-then-act --> <!-- include: organization-existing-only -->

<!-- include: organization-add-existing -->

SUCCESS: Once the call returns, confirm to the user that the node has been organized into the collection.
