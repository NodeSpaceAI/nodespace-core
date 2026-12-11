---
# What the rules on `done` ask for, and what each rejection means,
# and the commit that landed recorded before it. It ticks nothing:
# an item is ticked by whoever met it.
#
# Its `not_for` opens with the plain to-do. "close out the task to
# buy milk" ranks this skill above every tool skill on retrieval
# alone (0.859), so the procedure lane offers it; the penalty applies
# only when a request is nearer the `not_for` than the `use_for`, and
# the same sentence placed last, or reworded as an errand or a
# reminder, left the score where it was.
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c12
title: Completing an Issue
use_for: >-
  Close out an issue whose pull request has merged: record the commit that
  landed and mark it done, and resolve an issue that cannot be marked done
  because a blocker or an open item stops it. Use when the user wants an issue
  closed out, or it won't let them mark an issue done.
tools:
  - get_node_context
  - update_task_status
  - update_node
  - get_node
  - search_nodes
# A read, the commit, the status, and a repair.
max_iterations: 5
not_for: >-
  Close out or tick off a plain to-do or task that is not an issue. File a bug
  or record new work to be tracked. Find out why something fails and write it
  up as an issue. Continue or pick up work on an issue.
applies_to:
  - issue
  - checkbox
offered_for:
  - issue
role: procedure
---
An issue is finished when its change has landed and its checklist is complete: every checkbox under its `## Acceptance Criteria` header, and every one directly under it, is checked. Marking it done is the last write to an issue, and the one the rules guard most.

READ THE ISSUE FIRST: <!-- include: task-complete-read -->

EVERY ITEM IS CHECKED BEFORE IT IS DONE: an issue with an unchecked item cannot be marked done. Do not tick an item to get past this. An item is ticked when it is met, with the evidence the gates below describe posted as a comment on its checkbox. An item that is not met is work still to do, and an item that no longer applies is the user's to remove, not yours.

AN ISSUE UNDER A SPEC NEEDS A CHECKLIST: such an issue with no checkbox at all cannot be marked done. Its checklist is written from the spec's criteria when the spec is split into issues, and met afterwards, never the reverse. The spec's own criteria are not ticked: the spec is delivered when its issues are done, and the issue that carries an end-to-end check of the whole is where a criterion several issues meet together is shown to hold.

RECORD THE COMMIT THAT LANDED: once the pull request has merged, record in `commits` the commit that landed on the default branch, with its title and URL, before the issue is marked done. The commits recorded earlier from the branch do not stand in for it: after a squash merge they never reach that branch. <!-- include: task-complete-commits --> An issue whose change has not landed is not done: it stays Ready to Merge.

MARK IT DONE: <!-- include: task-complete-done --> An issue in review is not marked done by whoever did the work: it is reviewed first.

WHAT A REJECTION MEANS: the message names the cause, and each cause has one fix.
- An unchecked item: finish that item, or tell the user it cannot be met.
- No checklist on an issue under a spec: it is not done. Say so, and leave writing its checklist from the spec's criteria to Editing an Issue.
- A task it is blocked by is not finished: this stops an issue being started or put in review, and the blocker is finished or cancelled first.

<!-- include: enum-label -->

<!-- include: code-host-link -->

<!-- include: delivery-gates -->

<!-- include: rejected-write -->

WHEN DONE: tell the user the issue is done, what its checklist showed and the commit recorded.

ADAPTED FROM: the rationalizations, red flags and verification of the gates in addyosmani/agent-skills, MIT licence, copyright 2025 Addy Osmani.
