---
# Play Authoring (ADR-090 §6)
#
# The one built-in linked to a schema: `applies_to → play`. A turn
# that routes to it alone is held to plays, and `get_play` hands it
# the schemas of the types the rules walk, since a held turn cannot
# search for them.
#
# The rule shape is stated on `update_play`'s parameter schema
# (ADR-064 rule 1). The body holds procedure: read first, ask before
# a rules write, write the list whole, repair from the errors. Its two
# description rules are the fragments the shipped command reference
# renders (`PLAY_RULES`), so both audiences read one text.
#
# The description names changing a play and switching it, and says
# nothing of why a rule has not fired: that is Play Workflow State's
# request, and the two share every noun.
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c0c
title: Play Authoring
use_for: >-
  Change a Play automation: edit when a rule runs, its conditions, or its
  actions, add or remove a rule, or turn the Play on or off. Use when the user
  wants an automation, rule, or workflow to behave differently or to stop
  running.
# The `not_for` is what separates the two. Without it "why didn't the
# play trigger for that story?" led with this skill, 0.887 to Play
# Workflow State's 0.863, putting a write skill first on a question
# that asks for no change. With it Play Workflow State leads every
# such question (that one 0.863 to 0.846), and each request to change
# or switch a play scores exactly what it did without one.
#
# Worded as the diagnosis, not the verb. A first draft, "Why a rule
# has not fired, or what is still missing before it runs.", also
# lowered "make that rule fire only for high priority tasks" from
# 0.883 to 0.838, 0.006 above Play Workflow State: "fire" and "runs"
# are how a user asks to change a rule too. Guarded in
# `tests/it/live_skill_retrieval_stability.rs` by
# `play_change_requests_route_play_authoring` and
# `control_why_a_rule_has_not_fired_still_routes_play_workflow_state`.
#
# `route_clarify` is how the skill asks before a rules write.
# `search_nodes` finds a play by name; on a held turn its
# `node_type` is limited to `play`.
tools:
  - get_play
  - update_play
  - search_nodes
  - route_clarify
# Read, write, and two repairs of a rejected write.
max_iterations: 5
not_for: >-
  Diagnose why nothing happened for a node: which conditions are still unmet.
applies_to:
  - play
offered_for:
  - play
role: tool
---
This skill changes a Play: an automation made of rules, where each rule has a trigger (when it runs), conditions (what must hold) and actions (what it does). Use it to change what a rule does or when it runs, to add or remove a rule, or to turn the Play on or off.

<!-- include: play-authoring-find-first -->

READ THE PLAY FIRST: <!-- include: play-authoring-read -->

CHECK EVERY NAME AGAINST THE SCHEMAS: a condition or a binding walks from the triggering node through relationships to a field, and every name on that walk must be one the types declare. <!-- include: play-authoring-schemas -->

<!-- include: play-rule-descriptions -->

<!-- include: play-current-person -->

SAY WHAT WILL CHANGE, THEN ASK: before changing a Play's rules, tell the user in one or two plain sentences what the Play will do differently, and write only after they agree. <!-- include: play-authoring-ask-first --> Turning a Play on or off needs no question: the request already says exactly what to do.

WRITE THE WHOLE RULE LIST: <!-- include: play-authoring-write -->

<!-- include: play-stale-description -->

REPAIR A REJECTED WRITE: a write that is refused changes nothing and says why, naming the rule and the part of it (trigger, condition or action) in one of two ways. By the rule's name and the part's number counted from one: "rule `settle done task`, condition 2" is the second condition. Or by position counted from zero: "rule[0].condition[1]" is the second condition of the first rule. Fix exactly what each problem names and write again. Don't tell the user the change is made until a write has succeeded.

ON AND OFF: <!-- include: play-authoring-switch -->
