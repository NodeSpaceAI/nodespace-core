A task is finished when its checklist is: every checkbox under its `## Acceptance Criteria` header, and every one directly under it, is checked. Marking it done is the last write to a task, and the one the rules guard most.

READ THE TASK FIRST: <!-- include: task-complete-read -->

EVERY ITEM IS CHECKED BEFORE IT IS DONE: a task with an unchecked item cannot be marked done, whatever kind of task it is. Do not tick an item to get past this. An item is ticked when it is met, with the evidence the gates below describe written beneath it. An item that is not met is work still to do, and an item that no longer applies is the user's to remove, not yours.

AN ISSUE UNDER A SPEC NEEDS A CHECKLIST: such an issue with no checkbox at all cannot be marked done. Its checklist is written from the spec's criteria when the spec is split into issues: write it and then meet it, never the reverse. A task or an issue with no spec and no checklist is ordinary work, and is simply marked done.

MARK IT DONE: <!-- include: task-complete-done --> A task waiting for review is marked done by its reviewer, not by whoever did the work.

WHAT A REJECTION MEANS: the message names the cause, and each cause has one fix.
- An unchecked item: finish that item, or tell the user it cannot be met.
- No checklist on an issue under a spec: write the checklist from the spec's criteria.
- A task it is blocked by is not finished: this stops a task being started or put in review, and the blocker is finished or cancelled first.

<!-- include: delivery-gates -->

<!-- include: rejected-write -->

WHEN DONE: tell the user the task is done and what its checklist showed.

ADAPTED FROM: the rationalizations, red flags and verification of the gates in addyosmani/agent-skills, MIT licence, copyright 2025 Addy Osmani.
