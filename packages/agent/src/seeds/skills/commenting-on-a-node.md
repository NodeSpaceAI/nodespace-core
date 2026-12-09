---
# The one skill that teaches reading and writing a node's comments,
# to the local agent through its comment tools and to an agent
# outside the app through `nodespace comment` and `node get
# --comments`, from the same body. Deleting a comment is Node
# Deletion's, which holds the destructive tool.
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c24
title: Commenting on a Node
#
# Measured on the locked embedding model with the confusion matrix.
# The `use_for` names the act ("comment on", "post a comment") and
# not the verb "add": a wording that opened "Add a comment to a
# node" won every comment request but led "Add a new task to follow
# up with the vendor" and "add a task to call the roofer", taking
# `create_node`'s declared fields off those turns. Without the
# "post" clause "add a comment to the caching spec" scored 0.760;
# with it 0.775, Node Creation 0.780, so that request keeps this
# skill in the window without leading. The `not_for` takes "delete
# the comment I left on the venue list" from this skill (which led it
# at 0.865) to Node Deletion, which holds `delete_comment`. Its second
# sentence keeps "Add this note to my reading list collection" with
# Organization: without it this skill ranked second there on every
# rep and pushed Organization out of the top 3
# (`control_prompt_still_routes_organization_every_rep`). Its third
# keeps a question waiting on the user away from this skill: Stage 1
# writes "deal with pending question for me to reply to" for one, and
# with this skill leading on "reply" (0.849, now 0.791) the agent
# recorded an answer instead of asking the user. The guards and the
# cost to comment requests are in
# `commenting_not_for_leaves_comment_scores_unchanged`.
use_for: >-
  Comment on a node: post a comment on it or on words in its text, reply to a
  comment, edit a comment, read its comments and replies and what people said.
tools:
  - get_node
  - get_node_context
  - add_comment
  - reply_to_comment
  - edit_comment
  - search_semantic
  - search_nodes
max_iterations: 5
not_for: >-
  Delete a comment. Add a note to a collection, a folder or a list. A pending
  question waiting on the user to answer.
role: tool
---
When reading or writing the comments on a node:

FIND THE NODE: <!-- include: find-then-act -->

<!-- include: comment-read -->

<!-- include: comment-write -->

DELETING: a comment or a reply is deleted by the Node Deletion skill, which asks the user to confirm first.

SUCCESS: <!-- include: success-no-reverify -->
