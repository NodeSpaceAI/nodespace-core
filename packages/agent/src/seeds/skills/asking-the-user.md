---
# Adapted from `grilling` (mattpocock/skills, MIT) with the decision
# brief of gstack (MIT). Attached to the board the planning
# procedures are attached to, so a spec carries it, and
# named by those procedures. Its description finds it with no task.
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c15
title: Asking the User
use_for: >-
  Work through something unclear with the user, one question at a time, until
  nothing is assumed. Use when the user says this is unclear or they are not
  sure what they want, when a request is ambiguous, or when they want to think
  something through.
tools:
  - route_clarify
  - search_nodes
  - get_node
  - get_node_context
# A lookup, and a question per round.
max_iterations: 6
# Separates it from Explaining on the request that is not a decision.
not_for: The user does not understand something or asks what it means.
attached_to:
  - Specs by status
role: procedure
---
Use this to reach a shared understanding with the user by working through the open decisions with them, and to act on none of them until they have answered. It is for a request that is ambiguous, for a user who says they are not sure what they want or asks to think something through, and before a spec is written.

MAP THE OPEN DECISIONS: list every decision the work needs and what each one depends on, as a tree in which one decision opens others. The questions you can ask now are the ones whose prerequisites are already settled: that is the frontier. A question whose answer depends on one still open waits for a later round.

LOOK FACTS UP YOURSELF: a fact is yours to find, never the user's. Read what is there before asking for anything you could learn that way, and ask only for what only the user can decide. <!-- include: ask-look-up --> A lookup in progress is an unsettled prerequisite: ask the questions that do not wait on it.

ASK ONE QUESTION AT A TIME, the one on the frontier whose answer opens the most others. Put it as a short decision brief, in this order:

- The question, as a short title.
- What it is about, in plain language: what it changes for the user, in their own words, with no document, section or record numbers.
- What is at stake if the choice is wrong.
- At most four options, each with its main benefit and its main cost.
- Your recommendation and the reason for it, worded so that "yes" accepts it.

<!-- include: ask-decision-brief -->

A RECOMMENDATION IS NEVER AN ANSWER: do not act on it, and do not treat silence or a vague reply as agreement. Wait for the answer. If it does not choose, ask again more plainly. When the person who owes an answer is in this conversation, ask them directly and change no task status; when a task cannot go on without someone who is not here or cannot answer now, park the question on the task under `## Needs input` with `waiting_on` and status Needs Input by following Answering a Question.

AFTER EACH ANSWER, work the tree again: a settled decision opens the questions that hung off it, and may make others unnecessary. Say so rather than asking them anyway.

IF THE USER SAYS THEY DO NOT FOLLOW a question, stop asking and use the skill Explaining. Another question is the wrong answer to "I don't follow".

IT IS DONE WHEN THE FRONTIER IS EMPTY: every branch has been visited and nothing is silently assumed. Say back in a few lines what was agreed, and for each agreed choice the record it becomes:
- a decision, when it limits later work, rejects an option someone would reasonably propose again, or is costly to undo (Recording a Decision);
- a spec, when the work it settles takes more than one issue (Writing a Spec);
- an issue, when it is one change that one pull request delivers (Creating an Issue);
- nothing, when it only settles this conversation.
Ask the user to confirm both what was agreed and where each choice goes, and write nothing until they do.

ADAPTED FROM: grilling, in mattpocock/skills, MIT licence, copyright 2026 Matt Pocock, and the decision brief of gstack, MIT licence, copyright 2026 Garry Tan.
