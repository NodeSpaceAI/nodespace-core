---
# Adapted from the triage procedure of `mattpocock/skills` (MIT
# licensed). Found by the skill match whenever a change that did not
# come from a spec is about to be recorded. Shaping happens here, at
# creation: nothing is triaged later.
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c17
title: Creating an Issue
use_for: >-
  Record newly found work that has no spec as an issue: a bug report, a chore,
  or a follow-up found in the middle of other work. Use when asked to add,
  create, make, file or put on the backlog a new task, ticket or piece of work
  to be built, because a decision in effect may already decline it. Check it
  is not already built or declined, reproduce the bug, and write its brief and
  checklist so it is ready the moment it exists.
tools:
  - search_nodes
  - get_node
  - get_related_nodes
  - create_node
  - update_node
  - create_relationship
  - update_task_status
  - request_input
  - create_task
  - route_clarify
# Two finds, the issue, its brief and checklist, the project link, and
# the question that settles its size.
max_iterations: 14
applies_to:
  - issue
  - spec
  - checkbox
  - text
  - decision
offered_for:
  - issue
role: procedure
---
An issue is one change that one pull request delivers. Work that did not come out of a spec still has to be shaped before anyone can take it: a bug, a chore, something found in the middle of other work, a finding that was deferred. It is shaped when it is created, by whoever creates it, so that it is ready the moment it exists: one issue with a brief and a checklist, in its software project.

This procedure is adapted from the triage procedure of `mattpocock/skills` (MIT licensed), with its labels and state machine left out: whether an issue is ready is a search the procedure Implementing an Issue runs (an open issue with a checklist, no unfinished blocker, and nothing a rule would refuse to start), and its category is whatever its brief says.

STEP 1, IS IT ALREADY BUILT: look before creating anything. <!-- include: task-create-find-built --> Check the code as well. Tell the user where you looked and what you found. A request that is already built is not created: say where it lives and stop. One that is already filed is edited with Editing an Issue, not filed again.

STEP 2, WAS IT DECLINED BEFORE: <!-- include: decision-find-first --> A decision that records this as something that will not be done is the answer: tell the user what it says and why, and stop unless they want it reopened.

STEP 3, REPRODUCE A BUG BEFORE SHAPING IT: for a bug, follow the reporter's steps and say what happened. A bug that reproduces is shaped from what you saw. One that does not is reported as not reproducible, with the steps tried and what came back, and the user decides whether it is shaped at all. Never write down a bug nobody has seen.

STEP 4, ASK WHEN THE REQUEST IS UNCLEAR: what must be true, for whom, and what is out of bounds. Use the skill Asking the User, one decision at a time, and wait for each answer. Never fill a gap with a guess.

STEP 5, DECIDE HOW BIG IT IS, WITH THE USER: one change that one pull request delivers goes straight to a brief and a checklist, with no spec. Work that needs more than one issue, has limits someone must agree to first, or is built by several people gets a spec first, and its issues come from splitting it: follow Writing a Spec and do not create the work yet. A bug never gets a spec. When it is not plain which of the two this is, ask the user with Asking the User.

STEP 6, KNOW ITS PROJECT: every issue belongs to a software project, and cannot be started without one. Use the project the user named, or the one the work plainly belongs to. When you cannot tell, ask the user which with Asking the User, and create nothing until they say.

STEP 7, WRITE THE BRIEF: the title is short, a few words that name the change and about sixty characters at most. What will exist when it is done goes in the brief, the text under it: durable, so it stays true as the code changes, and behavioural, so it says what the result does and not how it is built. Name no file paths or line numbers. Say what is out of scope. Hold it: steps 7 to 9 are written together, in step 9.

STEP 8, WRITE THE CHECKLIST: the checkboxes are the issue's acceptance criteria and define done. The call in step 9 writes them under the issue's `## Acceptance Criteria` header, where the rule for finishing an issue and the search for ready issues both read them. Each is one condition that can be tested, stated as behaviour. Leave every one unchecked. An issue with no checklist is not ready: that search does not list it. Hold it too.

STEP 9, WRITE THE ISSUE IN ITS PROJECT: <!-- include: task-create-whole -->

WHEN A REQUEST IS DECLINED: when the user decides this will not be done, leave no open issue. Record a decision that says what will not be done and why, so STEP 2 finds it next time. <!-- include: decision-create --> If an issue was already created for it, cancel it. <!-- include: issue-cancel --> What will not be done is a standing rule with no work to wait for, so once they agree the decision goes straight from Proposed to In effect. <!-- include: decision-in-effect -->

WHEN YOU CANNOT GO ON WITHOUT AN ANSWER: when the user is the one who owes it, ask them directly and wait without changing status. When it must come from someone else, or cannot come now, do not leave the issue looking ready: post the question as a comment on it, link `waiting_on` to that person (leaving `assignee` unchanged) and set its status to Needs Input, as Answering a Question says. <!-- include: task-question-create --> Leaving it in Needs Input keeps it off Ready issues until the answer returns it to Open. Waiting for code review keeps In Review, and waiting for approval of a spec or decision keeps their own statuses.

<!-- include: enum-label -->

<!-- include: rejected-write -->

WHEN DONE: tell the user what was created, its project, its checklist, and whether it is ready now or waiting on a question or a spec. Do not start the work in the same turn.
