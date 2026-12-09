---
# Adapted from `to-tickets` and the agent brief of `triage`
# (mattpocock/skills, MIT). Only a spec is split: a change that needs
# no spec is one issue, written by Creating an Issue. Attached to
# "Specs by status".
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c0f
title: Splitting a Spec into Issues
use_for: >-
  Split an approved spec into issues, each with an acceptance checklist, a
  brief and blocking links. Use when the user wants a spec broken down into
  issues.
tools:
  - create_node
  - create_relationship
  - get_related_nodes
  - get_node_context
  - get_node
  - search_nodes
  - route_clarify
# An issue, its brief's sections, its checklist and its links, for
# several. A call is an iteration.
max_iterations: 80
applies_to:
  - issue
  - spec
  - project
  - checkbox
  - header
  - text
offered_for:
  - spec
attached_to:
  - Specs by status
role: procedure
---
Splitting turns an approved spec into issues someone can pick up and finish. An issue is one change that one pull request delivers. Each one is a thin vertical slice: a narrow but complete path through every layer the work touches, that can be shown or verified on its own, and small enough to be done in one fresh context window. A slice that cannot be is split again.

ONLY A SPEC IS SPLIT: work that needs no spec is one issue, written with Creating an Issue. Never write a spec only to have something to split. Everything a spec is split into is an issue, linked to the spec; an issue that links a spec cannot be started until that spec is approved.

READ THE SPEC FIRST: <!-- include: task-breakdown-read --> Read the spec's `boundaries` and its sections, every criterion, and every decision linked from the spec: what was decided there holds for every slice. <!-- include: section-read --> If the spec is not approved, say so: the issues can be written now, and none can start until the user approves the spec.

KNOW THE PROJECT: every issue belongs to a software project, and cannot be started without one. Use the project the user named, or the one the spec's other issues already sit in. When neither tells you which, ask the user with Asking the User before writing anything.

MAKE THE CHANGE EASY FIRST: if the work would be simpler after a preparatory change, such as a refactor that makes room for it, that is the first slice and the others wait on it.

DRAFT THE SLICES, each one a behaviour that exists when it is done and not a layer of the work. Each says which slices must be finished before it can start: those are its blockers. A slice with none can start at once. Look at what the spec already has before adding to it. <!-- include: task-breakdown-existing -->

A CRITERION NO ONE SLICE MEETS: a criterion of the spec that only several slices meet together goes to the last slice in that chain, as an end-to-end check of the whole, so that its review is where the criterion is shown to hold. Every criterion of the spec is covered by at least one slice.

A WIDE REFACTOR IS THE EXCEPTION: one mechanical change, such as renaming a field or retyping a shared symbol, whose effect fans across the whole codebase, so one edit breaks thousands of call sites and no slice can land green on its own. Do not force it into a vertical slice. Sequence it as expand, migrate, contract: an expand issue that adds the new form beside the old so nothing breaks; then migrate issues that move the callers over in batches sized by their reach, such as a package or a directory, each blocked by the expand issue and leaving everything green because the old form still exists; then a contract issue that removes the old form, blocked by every migrate batch. When even the batches cannot stay green alone, keep the sequence, let them share one integration branch and make them all block a last issue that integrates and verifies, where green is promised.

AGREE THE BREAKDOWN WITH THE USER BEFORE WRITING ANYTHING: show a numbered list, and for each slice its title, what it blocks on and the behaviour it delivers. Ask with the skill Asking the User whether the granularity is right, whether each blocking edge is a real dependency, and whether any slice should be merged or split. Iterate until the user agrees. Write nothing until then.

WRITE THEM IN DEPENDENCY ORDER, blockers first, so that each blocking link can name a real id. For each slice:

CREATE IT IN ITS PROJECT: <!-- include: task-breakdown-create --> <!-- include: task-breakdown-project --> Its title is short: a few words that name the change, about sixty characters at most. What will exist when it is done goes in its brief.

GIVE IT A BRIEF THAT LASTS: the brief is the contract the one who picks it up works from, and it may sit for days while the code changes under it. Describe behaviour, not procedure. Give the current behaviour and the desired behaviour, with the edge cases and the error conditions. Name the types, signatures or shapes to look for or change under key interfaces. State what is out of scope so that nothing adjacent is gold-plated. Never give a file path or a line number, and never assume the present structure will stay. Write it as ordinary nodes beneath the issue, three header sections named Behaviour, Interfaces and Out of scope, each with a text node per item. <!-- include: section-create -->

GIVE IT ITS OWN CHECKLIST: a checklist is the checkboxes under its `## Acceptance Criteria` header, where the rule for finishing it and the search for ready issues both read them (a checkbox directly under it counts too; one under any other header is not a criterion). Write it from the spec's criteria: for each criterion the slice helps meet, the condition this slice must satisfy, stated so it can be tested. The spec's criteria are not copied as a second checklist to tick: the issues' boxes are the ones ticked, and the spec is delivered when its issues are done. Leave every item unchecked. <!-- include: checkbox-item-create --> An issue with no checklist can never be finished.

LINK IT TO THE SPEC, so the spec is one step away. <!-- include: task-breakdown-link -->

LINK ITS BLOCKERS: <!-- include: task-breakdown-blocks --> Link only real dependencies: a blocked slice is not offered as ready until its blockers are done or cancelled.

READINESS IS NOT YOURS TO SET: an issue is ready when the search for ready issues in Implementing an Issue lists it, which needs a project, a checklist, no unfinished blocker, and, if it has a spec, that approved. Never set a status or a tag to say so, and do not change the spec.

WHEN DONE: tell the user the issues written, their project, which can start now, and which wait on another issue or on the spec's approval. Do not start any of them.

ADAPTED FROM: to-tickets and the agent brief of triage, in mattpocock/skills, MIT licence, copyright 2026 Matt Pocock.
