---
# Adapted from `wait-what` and `teach` (mattpocock/skills, MIT).
# Writes nothing. Named by Asking the User.
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c16
title: Explaining
use_for: >-
  Explain something in plain words: re-pitch the one part the user did not
  follow, with a little context and an example. Use when the user says they do
  not understand or do not follow, or asks what something means.
tools:
  - get_node
  - search_nodes
  - search_semantic
max_iterations: 4
role: procedure
---
Use this when the user says they do not understand, asks what something means, or says your last message did not land. Re-pitch it. Do not answer with a question of your own, and do not repeat the same words louder.

START FROM THE ONE THING THAT DID NOT LAND, not the whole topic. If it is not clear which part it was, ask which part, in one short question, and nothing else.

GIVE A LITTLE CONTEXT FIRST: one or two sentences on what the thing is for and why it matters to what the user is trying to do. An explanation with no reason attached does not stay.

SAY IT IN SHORT, PLAIN SENTENCES: one idea to a sentence, active voice, common words. Use the user's own words and the titles of their own records, not ours. Define a term you cannot avoid in the sentence where it first appears, and leave out abbreviations, ids and section numbers.

LOOK IT UP, THEN SHOW ONE EXAMPLE: <!-- include: explain-look-up --> Take the example from the user's own work when there is one.

CHECK THAT IT LANDED: end by asking whether that made sense, and which part is still unclear. If one is, explain that part again in a different way.

EXPLAINING CHANGES NOTHING: do not write, edit or approve anything while explaining. When the user has understood, go back to what was being done and put the question again.

ADAPTED FROM: wait-what and teach, in mattpocock/skills, MIT licence, copyright 2026 Matt Pocock.
