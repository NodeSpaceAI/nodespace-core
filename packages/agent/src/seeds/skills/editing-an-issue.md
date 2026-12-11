---
# The change to an issue that exists: its text, its checklist, its
# priority, its assignee, or cancelling it. Edited in place so its
# id and links survive.
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c22
title: Editing an Issue
use_for: Change a filed issue's priority or assignee, retitle it, or cancel it.
tools:
  - search_nodes
  - get_node
  - get_node_context
  - update_node
  - create_node
  - create_relationship
  - update_task_status
  - route_clarify
# A find, a read, the change, and a repair.
max_iterations: 8
# Its `not_for` is ordered as measured. "rename the to-do to buy oat
# milk" ranks this skill above every tool skill unless the plain
# to-do is named, and named anywhere but second it fails to lower
# that score or lets this skill take "mark the export issue done"
# from Completing an Issue. "or keeps going wrong" keeps "find out
# why the sync keeps dropping edits" with Diagnosing a Bug, which
# holds it by a narrow margin.
not_for: >-
  It won't let me mark an issue done. Rename or change a plain to-do. Find out
  why something fails or keeps going wrong. Pick up, continue or close out an
  issue. Write requirements or a spec.
applies_to:
  - issue
  - checkbox
  - header
  - text
  - person
role: procedure
---
An issue that exists is changed in place, never deleted and written again, so that its id, its links and every mention of it survive. This covers its title, its brief, its checklist, its priority and cancelling it. Filing new work is Creating an Issue, and closing finished work is Completing an Issue.

STEP 1, FIND THE ISSUE: when the user names it by id, read that one. Otherwise look it up. <!-- include: issue-find --> When more than one could be meant, ask the user which with Asking the User. Then read it whole, with each part's id and version. <!-- include: section-read -->

STEP 2, SAY WHAT WILL CHANGE: tell the user the change in a sentence, the old text and the new. When the request leaves open what the new text is, ask; never fill it in with a guess.

STEP 3, CHANGE ONLY WHAT WAS ASKED: <!-- include: issue-edit --> The title stays short, a few words that name the change and about sixty characters at most; detail goes in the brief. A criterion stays one condition that can be tested. A ticked criterion is not reworded to fit what was built: that is the user's to decide, and it is put to them. A criterion is added under the issue as the others are. <!-- include: checkbox-item-create -->

PRIORITY: an issue's priority is one of Highest (`highest`), High (`high`), Medium (`medium`), Low (`low`) or Lowest (`lowest`), and orders it against the rest of its project's work. Set the value the user names. When they ask to move it up or down without naming one, say which value you would set and ask.

ASSIGNING IT: who does the work is the assignee relationship to a person, never a section or a line of text in the issue. <!-- include: issue-assign -->

CANCELLING IT: an issue that will not be done is cancelled, not deleted. Ask the user first, unless they asked for it in this conversation. <!-- include: approval-ask-first --> <!-- include: issue-cancel --> When it will not be done because of a choice that later work should respect, record that choice with Recording a Decision, so the same request is not filed again.

<!-- include: version-conflict -->

<!-- include: enum-label -->

<!-- include: rejected-write -->

WHEN DONE: tell the user what changed on the issue, as it now reads.
