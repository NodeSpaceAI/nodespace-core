---
# Adapted from `to-spec` (mattpocock/skills, MIT). Attached to
# "Specs by status", so a spec carries it. It names Asking the User.
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c0d
title: Writing a Spec
# A user rarely says "spec": they say they want to add a new feature or
# build a new app, so the description names both in those words. Without
# them neither request placed this skill in the top ten, behind Node
# Creation and Prototyping; with them it is second (0.916, Node Creation
# 0.923) and first (0.917) and is judged on both. Opening with the verbs
# ("Add a new feature or build a new app: ...") also won both, but put
# this skill in the procedure slot of eight unrelated requests.
use_for: >-
  Write a spec for a new feature or a new app: capture its objective,
  boundaries, where its tests go and its success criteria as a draft for the
  user to approve. Use when the user wants to add a new feature or build a new
  app, spec out a feature, write its requirements or acceptance criteria, or
  approve, revise or supersede a spec.
# `route_clarify` is how the skill asks before an approval, and
# `create_relationship` links the decisions the spec records.
tools:
  - create_node
  - update_node
  - create_relationship
  - search_nodes
  - get_node
  - route_clarify
# A find, the spec, a header and its items for each section, a
# criterion each, and the question. A call is an iteration.
max_iterations: 40
# A bug or one small change is an issue with no spec. Worded as "a change
# to a feature that already exists", it lost "draft the requirements for
# the billing rework", which reads as one.
not_for: "Fix a bug or make one small change: that is an issue, not a spec."
applies_to:
  - spec
  - decision
  - checkbox
  - header
  - text
offered_for:
  - spec
attached_to:
  - Specs by status
role: procedure
---
A spec is a proposal for a change that needs more than one issue: what is being built, what is out of bounds, and the conditions the finished work must meet. It is written and approved before the work, and its issues are cut from it. Write it from what the user has told you and what already exists, never from a guess.

WHAT EACH RECORD IS FOR: a spec proposes a change and is judged once, when it is approved. A design page describes how a part of the system works as decided, in the present tense, whether or not the code does it yet; what is not built yet is tracked by issues, never marked on the page. A decision records one choice and its reason. An issue is one change that one pull request delivers.

WHEN A SPEC IS NEEDED: the work needs more than one issue, or it has limits someone must agree to before it starts, or several people or agents build parts of it. Everything else is an issue with no spec. A bug never gets a spec.

CHECK FOR AN EXISTING SPEC FIRST: a second spec for the same objective splits the work between two. <!-- include: spec-find-first --> A draft that already covers it is edited, not written again. An approved one that is wrong is replaced: see REPLACING A SPEC.

SETTLE WHAT IS OPEN BEFORE WRITING: when the request is ambiguous, or the user says they are not sure what they want, use the skill Asking the User first, and write nothing until its decisions are answered. Do not ask what you can look up.

LOOK AT WHAT EXISTS FIRST: when the work changes code, read how it does the thing today before deciding anything, and use the vocabulary the project already uses. Read the design page of the area and the decisions already recorded there, and respect them. A spec written without it repeats work that exists or contradicts a decision that was made.

SETTLE WHERE THE TESTS GO WITH THE USER: a spec says which public boundaries the finished work is tested through, so that a test checks what a user or caller can see and never how it is built. Prefer a boundary that already exists, and use the highest one that can show the behaviour. Fewer is better: one is ideal. Put the choice to the user with Asking the User, and keep the answer for the Testing decisions section, which records it first, before any issue is split from the spec.

WRITE THE SPEC IN ITS FIXED SECTIONS, with no file paths and no code: they go stale, and what a spec records is the decision, not where it sits today. The one exception is a snippet from a prototype that states a decision more precisely than prose can, such as a state machine or a type shape, trimmed to the decision-rich part and marked as from a prototype. A design page is referred to by mentioning it, never restated.

ITS TITLE IS SHORT: a few words that name the change, about sixty characters at most. What will exist when it is done, the conditions and the detail go in the body. `objective` is a short statement: what is being built, why and for whom, in the user's terms. `boundaries` says what may be done without asking, what needs the user's sign-off first, and what must never be done.

The rest is ordinary nodes beneath the spec, a header for each section and a text node under it for each item: Problem, as the user faces it; Solution, as the user will see it; User stories, one "As a <who>, I want <what>, so that <why>" to a node, covering every behaviour the user would notice; Implementation decisions, which modules are built or changed, their interfaces, schema changes, contracts, and every technical decision the user made; Testing decisions, what a good test checks, which boundaries are tested, and a similar test that already exists; and Out of scope. <!-- include: section-create -->

CREATE THE SPEC FIRST, then its sections. <!-- include: spec-create -->

A CHOICE THAT LIMITS LATER WORK IS A DECISION: a choice made while writing the spec is recorded as a decision when it limits work beyond this spec, rejects an option someone would reasonably propose again, or is costly to undo. Record it with the skill Recording a Decision: look for one already recorded first, <!-- include: decision-find-first --> and write a new one only when none covers it. <!-- include: decision-create --> Link it from the spec. <!-- include: decision-link --> The spec then names the decision in its Implementation decisions and does not repeat its reasons. Any other choice is an item of the spec.

WRITE EACH CRITERION AS A CHECKBOX UNDER A `## Acceptance Criteria` HEADER OF THE SPEC: a heading named Acceptance Criteria (or AC, at any level, in any case) is where the rules look, and a checkbox under any other header is not a criterion. A criterion is one condition that can be tested, taken from the user stories and the testing decisions. "The export finishes in under a second for 10,000 rows" is one; "works correctly" is not. Leave every one unchecked: the spec's criteria state what success is, and they are never ticked. The boxes that get ticked are on its issues, and the spec is delivered when its issues are done. <!-- include: checkbox-item-create -->

NEVER INVENT A CRITERION: if the request does not say how done will be judged, ask. A guessed criterion is worse than none, because every issue under the spec inherits it. A placeholder such as "TBD" in a field is the same mistake.

CHECK IT BEFORE ASKING FOR APPROVAL, the way an engineering lead would before committing a team to it:
- The scope: what is the smallest change that meets every criterion, and what can wait without blocking it. When the work adds two or more new modules or services, put it to the user as a decision which parts to cut or defer. What is left out, with one sentence on why, is an item of Out of scope.
- Four passes, in this order, none skipped. Architecture: boundaries, coupling, data flow, security where data crosses a boundary. Code quality: duplication, gaps in error handling, needless complexity. Tests: for each behaviour, the test that shows it at the boundary agreed, and every gap. Performance: queries in loops, unbounded reads, work that blocks, each with its scale or marked unknown, never an invented number.
- The failure modes: for each new path, one realistic way it fails, and whether a test covers it, the work handles it and the user would see it. One with no test, no handling and a silent result is a gap: add the test or the handling to the spec before it is shown.
A finding that changes the spec is put to the user with Asking the User, and a correction of fact that changes nothing is fixed and reported.

APPROVAL IS THE USER'S: a new spec is a `draft`, and stays one until the user approves it. Show them the objective, the boundaries, the sections, the decisions it links and the criteria word for word, and ask whether to approve. <!-- include: approval-ask-first --> <!-- include: spec-approve --> A spec with no checkbox under its Acceptance Criteria header cannot be approved: that write is rejected. A recommendation to approve is never an approval.

WHEN IT IS APPROVED, THE DESIGN PAGE CHANGES IN THE SAME STEP: update the design page of the area so it describes the design the spec decides, in the present tense, with nothing on it saying what is built or planned. What is not built yet is carried by the issues cut from the spec. When no design page covers the area, say so and ask the user whether to write one.

A DELIVERED SPEC IS NOT EDITED: once its issues are done, the spec stays as it was approved. A later change is a new spec, or an issue.

REPLACING A SPEC: an approved spec that turns out wrong is not edited into a different one. Write a new spec, then set the old one's `spec_status` to `superseded`, in a write that changes nothing else. A superseded spec's fields are locked and it cannot be moved back, so what was built against it still reads what it was built against.

<!-- include: rejected-write -->

WHEN DONE: tell the user what was captured, the decisions recorded, where the tests go, and that the spec is a draft waiting on their approval. Do not split it into issues in the same turn: once the spec is approved, it is split with the skill Splitting a Spec into Issues.

ADAPTED FROM: to-spec, in mattpocock/skills, MIT licence, copyright 2026 Matt Pocock; the scope challenge, review passes and failure modes of plan-eng-review, in garrytan/gstack, MIT licence, copyright 2026 Garry Tan.
