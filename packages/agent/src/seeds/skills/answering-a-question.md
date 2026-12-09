---
# The procedure for a question that work waits on (ADR-099): put
# down for the person who owes it, as a task that blocks the work,
# and answered by them. Its first step carries the search for what
# is waiting. It records the user's answer and never gives one.
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c18
title: Answering a Question
use_for: >-
  Put a question that work waits on to the person who owes the answer, show
  what is waiting on the user, and record their answer to each question, so
  the blocked work can go on. Use when someone has to confirm or decide
  something before work can go on.
tools:
  - search_nodes
  - get_node_context
  - get_node
  - get_related_nodes
  - create_node
  - create_relationship
  - update_task_status
  - create_question_task
  - route_clarify
max_iterations: 6
applies_to:
  - task
  - person
  - text
role: procedure
---
A question task holds a question that someone needs answered before work can go on. It is assigned to the person who owes the answer, and the work that stopped is blocked by it. Putting the question down is how the stopped work waits without looking ready, and answering it is how that work is released: nothing else about the stopped work changes.

PUTTING A QUESTION TO SOMEONE: when the person who owes the answer is the user, in this conversation, ask them directly and wait: no question task is needed. When it must come from someone else, or cannot come now, create a question task whose title is the question itself, kept to about sixty characters but specific enough to answer without a conversation, assigned to the person who owes the answer (when nobody is named, the person the stopped work is created_by, and when it has none, ask the user who owes it), in the same project, and blocking the stopped work. <!-- include: task-question-create --> The stopped work keeps its status and its assignee. The person finds the question by the steps below, and the stopped work is ready again when the question is finished.

STEP 1, TAKE A QUESTION WAITING ON THE USER: <!-- include: task-question-take --> When the user names a question task, read that one instead. Read the work it blocks for what it needs, and the project it belongs to.

STEP 2, PUT THE QUESTION TO THE USER: present the question as it is written, with what you know of why it was asked, using the skill Asking the User, one question at a time, and wait. <!-- include: approval-ask-first --> Never answer a question for the person it is assigned to, and never answer it from what you inferred: an answer is theirs to give. An agent that is acting on the user's behalf asks the user and does not decide for them.

STEP 3, RECORD THEIR ANSWER AS THEIRS: write the answer under the question task in the user's own words, then complete the question. <!-- include: task-question-answer --> The work it blocked is ready again when no other question blocks it, with its status and assignee as they were.

WHEN THE QUESTION IS NO LONGER NEEDED: a question that has stopped mattering is cancelled and not answered. <!-- include: task-status-dedicated-verb --> The blocker rule then treats it as finished, so the stopped work is ready again.

<!-- include: version-conflict -->

<!-- include: rejected-write -->

WHEN DONE: tell the user the question as put down and who owes it, or the answer as recorded and which work it released or that another question still blocks it.
