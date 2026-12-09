An issue is finished when its change has landed and its checklist is complete: every checkbox under its `## Acceptance Criteria` header, and every one directly under it, is checked. Marking it done is the last write to an issue, and the one the rules guard most.

READ THE ISSUE FIRST: <!-- include: task-complete-read -->

EVERY ITEM IS CHECKED BEFORE IT IS DONE: an issue with an unchecked item cannot be marked done. Do not tick an item to get past this. An item is ticked when it is met, with the evidence the gates below describe written beneath it. An item that is not met is work still to do, and an item that no longer applies is the user's to remove, not yours.

AN ISSUE UNDER A SPEC NEEDS A CHECKLIST: such an issue with no checkbox at all cannot be marked done. Its checklist is written from the spec's criteria when the spec is split into issues, and met afterwards, never the reverse. The spec's own criteria are not ticked: the spec is delivered when its issues are done, and the issue that carries an end-to-end check of the whole is where a criterion several issues meet together is shown to hold.

RECORD THE COMMIT THAT LANDED: once the pull request has merged, record in `commits` the commit that landed on the default branch, with its title and URL, before the issue is marked done. The commits recorded earlier from the branch do not stand in for it: after a squash merge they never reach that branch. <!-- include: task-complete-commits --> An issue whose change has not landed is not done: it stays `ready_to_merge`.

MARK IT DONE: <!-- include: task-complete-done --> An issue in review is not marked done by whoever did the work: it is reviewed first.

WHAT A REJECTION MEANS: the message names the cause, and each cause has one fix.
- An unchecked item: finish that item, or tell the user it cannot be met.
- No checklist on an issue under a spec: it is not done. Say so, and leave writing its checklist from the spec's criteria to Editing an Issue.
- A task it is blocked by is not finished: this stops an issue being started or put in review, and the blocker is finished or cancelled first.

<!-- include: code-host-link -->

<!-- include: delivery-gates -->

<!-- include: rejected-write -->

WHEN DONE: tell the user the issue is done, what its checklist showed and the commit recorded.

ADAPTED FROM: the rationalizations, red flags and verification of the gates in addyosmani/agent-skills, MIT licence, copyright 2025 Addy Osmani.
