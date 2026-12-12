---
# The procedure for work waiting on a person's answer: the stalled task
# takes needs_input with waiting_on naming that person and the question
# under its Needs input heading. Attached to the shipped "Waiting on you"
# saved query. It records the user's answer and never gives one.
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c18
title: Answering a Question
use_for: >-
  Put a question that work waits on to the person who owes the answer, show
  what is waiting on the user, and record their answer to each question, so
  the blocked work can go on. Use when someone has to confirm or decide
  something before work can go on.
tools:
  - run_query
  - search_nodes
  - get_node_context
  - get_node
  - get_related_nodes
  - create_node
  - create_relationship
  - update_task_status
  - request_input
  - route_clarify
max_iterations: 6
applies_to:
  - task
  - issue
  - person
  - text
  - header
attached_to:
  - Waiting on you
role: procedure
---
A task or issue that cannot go on without a person takes the status Needs Input and names that one person in `waiting_on`; when someone else must answer, naming them replaces the first person. The `assignee` still names who does the work and stays unchanged. The question and its answer are written on that task under its `## Needs input` heading. Taking Needs Input keeps the task off ready queues and is not starting the work: a task whose spec is unapproved, or that is blocked, can still take Needs Input, and naming nobody in `waiting_on` is the one reason the move is refused. Waiting for code review keeps In Review, and waiting for approval of a spec or a decision keeps their own statuses (Draft or Proposed) — never use Needs Input for those.

PUTTING A QUESTION TO SOMEONE: when the person who owes the answer is the user in this conversation, ask them directly and wait: change no status and write nothing. When the answer must come from someone else, or cannot come now, write the question under a `## Needs input` heading on the stalled task — specific enough to answer without a conversation — link `waiting_on` to the person who owes the answer (when nobody is named, the person the stalled task is `created_by`, and when it has none, ask the user who owes it), and move the task to Needs Input, keeping its `assignee` unchanged. <!-- include: task-question-create --> Write a separate question task only when one answer holds up several items: that question task takes Needs Input with `waiting_on` naming who owes the answer and the question under its `## Needs input` heading (or as its title), in the project, and each stalled item is linked as blocked by it (`blocks`).

STEP 1, TAKE WHAT IS WAITING ON THE USER: <!-- include: task-question-take --> When the user names a task or issue, read that one instead. Read its `## Needs input` section (and any work it blocks when it is a separate question task) and its project.

STEP 2, PUT THE QUESTION TO THE USER: present the question as it is written, with what you know of why it was asked, using the skill Asking the User, one question at a time, and wait. <!-- include: approval-ask-first --> Never answer a question for the person it waits on, and never answer it from what you inferred: an answer is theirs to give. An agent that is acting on the user's behalf asks the user and does not decide for them.

STEP 3, RECORD THEIR ANSWER AS THEIRS: write the answer under the `## Needs input` heading in the user's own words, attributed as theirs, then return the task to its prior status: Open if work had not started, or In Progress if work on it had already started (`started_at` is set or work was underway). When the item is a separate question task blocking other work, mark it Done instead so the items it blocked are ready again. <!-- include: task-question-answer --> Its `assignee` stays as it was.

WHEN THE QUESTION IS NO LONGER NEEDED: on a stalled task, record under `## Needs input` that the question no longer applies and return the task to Open (or In Progress). On a separate question task, cancel it so the blocker rule treats it as finished. <!-- include: task-status-dedicated-verb -->

<!-- include: enum-label -->

<!-- include: version-conflict -->

<!-- include: rejected-write -->

WHEN DONE: tell the user the question as written, who it waits on and the status set, or the answer as recorded and the status the work returned to (or which blocked items it released).
