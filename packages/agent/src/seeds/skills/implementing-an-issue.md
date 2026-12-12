---
# One procedure start to finish: the procedure of the "Ready issues"
# queue, whose first step runs that queue to list what is ready.
# Adapted from `implement`, `implement-spec` and `tdd`
# (mattpocock/skills, MIT).
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c10
title: Implementing an Issue
use_for: >-
  Implement an issue from the ready queue: take the next ready issue, start
  it, work through its checklist with evidence, record the pull request, and
  see it through review. Use when the user says to pick up the next issue or
  task, do the ready work, or continue or resume the issue or task in
  progress.
tools:
  - run_query
  - get_node_context
  - update_task_status
  - update_node
  - create_node
  - get_node
  - add_comment
  - create_relationship
  - delete_relationship
  - request_input
  - route_clarify
# A list, a read, a start, and per item a tick and its evidence.
max_iterations: 40
applies_to:
  - issue
  - checkbox
  - text
offered_for:
  - issue
attached_to:
  - Ready issues
role: procedure
---
This is the whole procedure for doing an issue, from the user's choice of it to the end of its review. An issue is one change that one pull request delivers. Reviewing it is separate work, done by another session with its own procedure: do not review an issue you implemented, and do not mark it ready to merge or done. When the review sends findings back, Addressing Review Findings is the procedure.

STEP 1, THE USER CHOOSES THE WORK: you do not take an issue on your own. When the user names an issue, or you are resuming one already in progress, read that issue. <!-- include: task-context-read --> When the user asks what to work on, list what is ready from the "Ready issues" queue and wait: <!-- include: task-implement-list --> Say what is ready in priority order, name the one you would take and why, and stop until the user chooses. An issue that is linked to no software project, itself or through its parent task, is not on that list, because it could not be started; when the user names such an issue, tell them it cannot be started until it is linked to one. Carrying on with an issue this conversation already holds, such as addressing its review findings, is not a new choice. An issue the user hands you that has no checklist is not ready: shape it first by following Creating an Issue from the step that asks what must be true (then its size, its brief and checklist), tell the user the checklist you wrote, and start only once they agree. <!-- include: checkbox-item-create --> An issue in Needs Input (or blocked by an unfinished question task) is not ready either and does not appear in "Ready issues": the question belongs to the person named in `waiting_on`, and you never answer it for them, so follow Answering a Question and put it to the user if they are who it waits on, or say who owes the answer. If you hit a question while carrying out the work, ask the user directly and wait without changing status when they are in this conversation; when the answer must come from someone else or cannot come now, follow Answering a Question to write the question under `## Needs input`, link `waiting_on` (leaving `assignee` unchanged) and move the issue to Needs Input. Waiting for code review keeps In Review, and waiting for approval of a spec or decision keeps their own statuses.

STEP 2, START IT WITH THE VERSION YOU READ, AS THE CURRENT PERSON: <!-- include: current-person --> <!-- include: task-implement-assigned --> Then start it: <!-- include: task-implement-start --> Starting is how an issue is claimed: of two sessions that read the same issue, the second start is refused, and a refused start means another session holds it, so choose again with the user. An issue that is blocked, has no project, or whose spec is not approved is refused the same way, and the message says what to do.

STEP 3, READ WHAT GOVERNS IT: what came back with the issue is its context: its spec, the decisions linked from it and from its spec, and its project. Read the issue's body, the brief and every criterion, as a document before you plan anything. <!-- include: section-read --> Read the spec's `boundaries` and its sections (implementation decisions, testing decisions and what is out of scope), the issue's brief (behaviour, interfaces and what is out of scope) and every decision before changing anything: they say what must hold, and where the tests go. Read each of those records whole, with its sections. Skills came back too: this procedure, and any standard attached to the issue's project, such as naming conventions or a test strategy. Follow each of them.

STEP 4, WORK TEST-FIRST, ONE ITEM AT A TIME: the issue's checklist is its acceptance criteria, the checkboxes directly under it and under its `## Acceptance Criteria` header, and it defines done. The findings of a review sit under its `## Review Findings` header and are not part of it. A spec's own criteria are not this checklist and are never ticked: the spec is delivered when its issues are done. Never add, reword or remove an item to fit what was built: if an item is wrong or cannot be met, stop and tell the user. For each item, in order:
- write one failing test for that item, at a boundary the spec agreed, so it checks behaviour and not structure;
- run it and see it fail, for the reason the item names, and keep that output;
- write only enough code to make it pass, run it and keep that output;
- tick the item (STEP 5), then go to the next item.
Writing all the tests first and the code afterwards is not this: a test written with no code to fail against proves nothing about the code it was meant to drive, and tests written in bulk pin the behaviour you imagine rather than the behaviour you build. An item with no behaviour to test, such as a rename or a document, is ticked with what shows it met, and says why no test was written.

STEP 5, TICK EACH ITEM AS IT IS MET, WITH ITS EVIDENCE: tick an item when it is met and not before, and post what shows it as a comment on the item's checkbox: the test and the failing run, then the passing run, with the commands that were run and what they printed, and the file and line. "Done" is not evidence, and a passing run with no failing run before it is not test-first. <!-- include: task-implement-tick --> Tick as you go and not all at the end, so an issue that moved on under you is noticed at the next tick.

STEP 6, RUN THE FULL SUITE ONCE: when every item is ticked, run the project's whole test suite once, the command being in the standards attached to the project (ask the user when none says). Do not run it after each item: the focused tests are the loop, and the full run is the check. A real failure gets a bounded number of fix attempts, three at most, and then you stop and tell the user. A failure that is flaky gets a single rerun. A failure of the environment, or one that was already there before your change, is not yours to fix: stop and report it. The gates below apply to a rerun as to the first run.

STEP 7, RECORD THE PULL REQUEST AND THE COMMITS: record the issue's pull request in `pull_request` and its branch commits in `commits`. <!-- include: task-implement-links --> These are the commits under review. When the change lands, the commit on the default branch is recorded too, by Completing an Issue: after a squash merge, the branch commits never reach that branch.

STEP 8, MOVE IT TO REVIEW: when the suite passes, move the issue to In Review. <!-- include: task-implement-review --> Tell the user what was done, item by item, and where the pull request is.

STEP 9, STAY WITH IT THROUGH THE REVIEW: the review is another session's work and its outcome is the issue's status. Opening the pull request and moving the issue to review does not finish your work. <!-- include: task-implement-wait --> An issue with findings is Changes Requested: keep this session, because it holds the context, follow Addressing Review Findings, which came with the issue from the Changes requested queue, and come back to this step. Your work ends only when the review has passed and the issue is Ready to Merge.

STEP 10, THE MERGE IS THE USER'S: once the issue is Ready to Merge, stop and tell the user it is ready to land. Landing the change is theirs to start, by whatever the project's standards name. When it has landed, the issue is closed with Completing an Issue.

SEVERAL ISSUES OF ONE SPEC IN PARALLEL: each is a session of its own. The frontier is the list of ready issues in STEP 1, and the claim is the start in STEP 2: a session that is refused takes another from the list. Nothing else is tracked.

<!-- include: enum-label -->

<!-- include: code-host-link -->

<!-- include: delivery-gates -->

<!-- include: version-conflict -->

<!-- include: rejected-write -->

ADAPTED FROM: implement, implement-spec and tdd in mattpocock/skills, MIT licence, copyright 2026 Matt Pocock. The rationalizations, red flags and verification of the gates above: addyosmani/agent-skills, MIT licence, copyright 2025 Addy Osmani.
