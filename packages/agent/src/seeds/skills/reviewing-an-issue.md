---
# The procedure of the "Awaiting review" queue, for whoever works
# it, and never the session that implemented the issue. Adapted from
# `code-review` (mattpocock/skills, MIT), the review triage of
# OneRedOak/claude-code-workflows (MIT) and the plan-completion
# audit of garrytan/gstack (MIT).
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c11
title: Reviewing an Issue
use_for: >-
  Review an issue that is awaiting review: check the pull request and the
  evidence against the issue's checklist and the project's standards, record
  each finding and the review's outcome, and approve it or send it back. Use
  when the user asks for a review of finished work, or to work the review
  queue.
tools:
  - run_query
  - get_node_context
  - get_node
  - update_task_status
  - update_node
  - create_node
  - add_comment
  - route_clarify
# The reads, a note, a section and its items, and per finding a
# write and a decision.
max_iterations: 40
# Separates it from Recording a Decision in the procedure lane on a
# request to point an issue at a decision; the matrix holds it.
not_for: Link or point one record at another.
applies_to:
  - issue
  - checkbox
  - header
  - text
offered_for:
  - issue
attached_to:
  - Awaiting review
role: procedure
---
This is the whole procedure for reviewing an issue that is waiting for review, from taking it to recording the outcome. The work itself is the implementer's: do not finish, fix or extend what you are reviewing. The findings you record are addressed by the session that implemented the issue.

STEP 1, TAKE AN ISSUE AWAITING REVIEW: <!-- include: task-review-take --> When the user names an issue, read that one. <!-- include: task-context-read -->

STEP 2, MAKE SURE YOU ARE NOT ITS IMPLEMENTER: a session knows what it did. If in this conversation you started the issue, ticked an item, posted its evidence or changed its pull request, you implemented it: stop, and tell the user that another session must review it. You review with nothing but the issue, what governs it and the change.

STEP 3, READ THE ISSUE AND WHAT GOVERNS IT: read its checklist and its comments, where the evidence for each item is posted as a comment on its checkbox. <!-- include: task-review-read --> Read its spec's criteria, `boundaries` and sections, and every decision linked from the issue and from its spec: they say what the work had to respect. Read each of those records whole, with its sections. <!-- include: section-read --> Open the pull request in its `pull_request` and read the change itself. An issue with no spec is reviewed against its own brief and checklist, and you say so in the note. Follow any standard that came back with the issue: a project's own review rules are attached to it.

A RE-REVIEW IS A DELTA: when the issue's comments already hold a review note of an earlier round (a comment opening with "Review note ("), this is a re-review. Read that comment and the earlier findings, then read only the commits recorded after the one whose hash the note says it reviewed through, not the whole change again. Read the whole change only when a comment on the issue that opens with "Re-review note (" recommends it or when a commit reaches something an earlier finding was about and the delta alone does not show it met. Say which earlier findings are now met, and write a finding afresh only for what the new commits broke or left unmet.

STEP 4, PASS ONE, AGAINST THE SPEC: this pass reads the change against what was asked and reports what is missing, unrequested or wrong, quoting the spec. Account for every item of the spec, its criteria and the issue's checklist, and mark each one done, partial, not done, changed or unverifiable, with the evidence cited: the test, the file and line, or the output. An item ticked with no evidence, or with evidence that does not show it, is not met. Then list every change in behaviour the spec did not ask for. Write the accounting as a section of the issue so the outcome is on the issue and not only in this conversation. <!-- include: section-create --> Name the section "Review against the spec", with one text node per item, each beginning with its mark.

STEP 5, PASS TWO, AGAINST THE STANDARDS: this is a separate pass and is never merged with the first. Read the change against the standards attached to the project: its naming, its test strategy, its review rules. A change that meets every item of the spec can still break a standard, and a standard is not a reason to call an item of the spec unmet.

STEP 6, PASS THREE, THE CHANGE ITSELF: this is a separate pass and is never merged with the other two. Read the change for what a spec and a standard do not ask about: security where input crosses a boundary, performance with the scale it matters at named or marked unknown, and needless complexity that can be simplified with behaviour kept. Every finding of this pass has the source `change`. Report only what you can point to in the change, and do not restate what the first two passes found.

STEP 7, A WEAKENED CHECK GOES TO THE USER: a change that weakens a check, in the sense of the gates below, is never decided by you and never by its implementer, whatever the reason given. For each one, put it to the user as restore or keep, with what was weakened, why it was changed, and your recommendation. <!-- include: ask-decision-brief --> Record their answer as a finding: restore is decided fix, and keep is decided reject, with their answer as the reason.

STEP 8, RECORD EVERY FINDING, THEN DECIDE EACH ONE: state a severity for each finding: critical (breaks the spec, loses data or opens a security hole), important (a defect or a broken standard that should not merge) or suggestion (an improvement the change can merge without). Give each one line naming the engineering principle behind it, such as a boundary that needs validating or a name that hides intent. Write each critical or important finding as a checkbox under the issue's `## Review Findings` heading, with its source (spec, standards or change), your confidence and its severity, before any is decided or fixed. <!-- include: task-review-finding --> Three passes give three sets of findings: keep them apart by their source. A finding two reviewers raised independently counts for more, and several findings of one root cause are one finding, so write it once and say it. A suggestion is not a finding: post it as a comment on the issue that opens with "Suggestion (" and its source and the principle, never as a checkbox, so it needs no decision and does not hold the issue in review. <!-- include: task-review-note --> Then give each critical or important finding a decision, with the reason: fix, defer or reject. <!-- include: task-review-decide --> A finding that has no decision stops the move out of review.

DEFER NEEDS A SIZE NOTE: decide defer only when the reason opens with "size small", "size medium" or "size large" and then says what makes it not worth doing now. A finding that is small, whose context is already loaded and that needs no new investigation is decided fix, not defer. Defer what needs its own investigation, touches other work in flight or is large. A fix that needs a decision of the user is put to the user, not deferred.

STEP 9, RECORD THE OUTCOME: post what was checked and what was found as a comment on the issue, opening with "Review note (" and naming the full hash and title of the last commit you reviewed through, so a re-review knows where to start. <!-- include: task-review-note -->

STEP 10, PASS IT OR SEND IT BACK: when no finding is left to fix, and nothing that governs the issue is broken, pass it. <!-- include: task-review-pass --> An issue that passed is ready to merge and not done: done is set when the change lands, by Completing an Issue. Otherwise send it back with its findings. <!-- include: task-review-return --> Tell the user the outcome either way. An issue sent back returns to review when its implementer has fixed it. <!-- include: task-review-wait -->

<!-- include: enum-label -->

<!-- include: code-host-link -->

<!-- include: delivery-gates -->

<!-- include: version-conflict -->

<!-- include: rejected-write -->

ADAPTED FROM: code-review in mattpocock/skills, MIT licence, copyright 2026 Matt Pocock; review-triage and review-skill-example in OneRedOak/claude-code-workflows, MIT licence; the severity tiers, delta re-review and defer criteria of this repository's own review commands, as a source of ideas; plan-completion and the review checklist in garrytan/gstack, MIT licence. The rationalizations, red flags and verification of the gates above: addyosmani/agent-skills, MIT licence, copyright 2025 Addy Osmani.
