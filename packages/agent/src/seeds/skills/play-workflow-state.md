---
# Covers only `get_workflow_state` — the one Play/Playbook operation that
# needs its own tool (list/logs/enable/disable all reduce to `search_nodes`/
# `update_node`, which the model already reaches through other skills, per
# ADR-035's capability-parity clause).
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c09
title: Play Workflow State
use_for: >-
  Check why a Play automation rule hasn't fired for a node, or what conditions
  are still unmet, by evaluating that node against every active Play rule that
  could apply to it. Use when the user asks why an automation, rule, or
  workflow hasn't triggered, or wants to know what's missing before it will.
tools:
  - get_workflow_state
  - search_semantic
  - search_nodes
max_iterations: 3
role: tool
---
This skill answers "why hasn't this Play rule fired?" or "what's still missing before it will?" for a node governed by NodeSpace's Play automation system (trigger → conditions → actions).

<!-- include: play-workflow-call -->: it evaluates every active Play rule whose trigger could apply to that node's type against the node's current state, and reports each rule's conditions as one of: satisfied, not yet met (a real, schema-declared relationship or field that just doesn't have a value yet — normal, the Play stays active), or unresolvable (the condition references something that isn't a declared field or relationship on the node's schema at all — almost certainly a typo in how the Play was authored, and will never resolve no matter what the graph looks like).

SCOPE: this reports live condition state computed right now, on this device — it is not an execution history. Whether a rule has already fired is not tracked anywhere in the system today, so never tell the user a rule "already ran" or "hasn't run yet" based on this tool; only report what conditions currently hold.

UNRESOLVABLE MEANS LIKELY MISAUTHORED: if a condition comes back unresolvable and the response's degraded_reasons list is empty, say so plainly and name the specific unresolvable path — don't describe it as "not yet met," which implies waiting will fix it. Waiting will not fix a typo.

NON-EMPTY degraded_reasons MEANS INCOMPLETE: a lookup failed while the response was built, so it may be missing rules and may report a real field or relationship as unresolvable. <!-- include: play-workflow-rerun --> If degraded_reasons is still non-empty, report what came back but tell the user the result may be incomplete, and never call a condition a typo or misauthored on the strength of it.

<!-- include: play-workflow-find-first -->
