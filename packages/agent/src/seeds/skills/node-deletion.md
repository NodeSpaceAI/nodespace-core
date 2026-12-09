---
# The body of the Node Deletion skill, including the
# shared find-then-act, single-item-per-call, and success-means-stop rules.
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c06
title: Node Deletion
# Destructive verbs ONLY. Two rules, both learned from
# measurement, and both about what an embedding encodes.
#
# 1. No generic noun tail. An earlier wording ended "...remove,
#    delete, or trash a node or record", and that trailing noun
#    made this skill an attractor for anything node-shaped: it
#    was retrieved on turns that recorded a decision, marked a
#    status, set a due date, and asked a plain question. Every
#    one of those prompts is *about* a node or record; only the
#    verb distinguishes them.
#
# 2. NO DISCLAIMER NAMING OTHER OPERATIONS. The fix for (1)
#    appended "— not to record, update, mark, or look something
#    up", which made things worse in a way prose review cannot
#    catch: embeddings have no notion of negation. A sentence
#    listing "record, update, mark, look up" embeds NEARER those
#    intents, not further from them. The disclaimer meant to
#    exclude update requests is what pulled this skill onto them.
#
#    Measured on the locked model, write turn "The five-day one
#    got signed off — mark it that way": this skill was in the
#    Stage-2 top-3 on ALL 18 turns of a 6-rep run, including all
#    three that then failed for want of `update_node`. The word
#    "mark" in the disclaimer is in the user's prompt.
#
# The rule this encodes: a retrieval description may contain only
# words for what the skill DOES. Scoping ("use this only when…")
# belongs in the instruction subtree, which the model reads as
# text — not in the description, which is what gets embedded.
use_for: >-
  Delete, remove, erase, purge, discard, trash, drop, or get rid of stored
  content. Take something out of the knowledge graph permanently.
# `delete_comment` is here, not on Commenting on a Node: it removes
# what a person wrote, so the skill that offers it takes the
# destructive score bar, and a request to delete is routed here by
# its verb. Commenting on a Node keeps the ordinary bar for reading
# and writing comments.
tools:
  - delete_node
  - delete_comment
  - get_node
  - search_semantic
  - search_nodes
max_iterations: 3
role: tool
---
<!-- include: node-deletion-wrong-skill -->

When deleting a node:

FIND THEN DELETE: <!-- include: find-then-act --> <!-- include: node-deletion-delete-call -->

<!-- include: comment-delete -->

<!-- include: single-item-per-call -->

SUCCESS: <!-- include: success-no-reverify -->
