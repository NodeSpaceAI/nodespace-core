---
id: 3e9a7c14-5d28-4b61-8f0c-6a2d9e4b7c13
title: Recording a Decision
use_for: >-
  Record an architecture or design decision the team has made: the choice, the
  alternatives rejected and the reasons. Also supersede an earlier decision
  with a new one.
tools:
  - create_node
  - update_node
  - create_relationship
  - search_nodes
  - get_node
  - create_task
  - route_clarify
max_iterations: 12
not_for: >-
  Pick up, continue or close out an issue, or mark it done. Write requirements
  or a spec. Find out why something fails.
applies_to:
  - decision
  - spec
  - issue
  - text
offered_for:
  - decision
role: procedure
---
A decision records a choice that later work has to respect, and why it was made: what was chosen, what was turned down, and what follows from it. Its title states the decision, and its body is the text beneath it.

WHEN A CHOICE DESERVES A DECISION: record one when a choice limits work beyond the issue it came up in, when it turned down an alternative someone would reasonably propose again, or when undoing it later would be costly. A detail of one issue that nothing else depends on is not a decision: it belongs in that issue.

LOOK FOR AN EXISTING DECISION FIRST: <!-- include: decision-find-first --> A decision already recorded on the subject is linked, or superseded when the choice has changed. It is not written a second time.

WRITE IT: the title is the decision itself, stated as what was decided ("Sessions are stored server-side"), not as a topic ("Session storage"), and kept short: about sixty characters at most, with the detail in the body. The body says the context, the choice, the alternatives turned down and why, and the consequences. <!-- include: decision-create -->

ITS STATUS: a new decision is Proposed, and it moves on only when the user agrees to it, which is theirs to say: ask, unless the user has already made the choice in this conversation. <!-- include: approval-ask-first --> Once they agree, the status says whether work is left to do: Accepted is agreed with work outstanding, and In effect is a standing rule or work already built.

A STANDING RULE OR WORK ALREADY BUILT: it goes straight from Proposed to In effect, and needs no issue. <!-- include: decision-in-effect --> A decision with an unfinished issue linked to it is not in effect yet.

WORK STILL TO DO: link or file the issue that carries it out first, then accept the decision. Look for that issue: <!-- include: decision-task-find --> When no unfinished issue carries it out, ask whether to file one, and once they say yes, file it with a brief and a checklist in its software project, as Creating an Issue shapes one, asking the user which project when you cannot tell: <!-- include: task-create-whole --> Then link the issue, found or filed, and accept: <!-- include: decision-accept --> A link from a spec does not count. While no unfinished issue is linked, the decision stays Proposed. Set an accepted decision to In effect once its work is built and no linked issue is unfinished. When more work is filed for it, link that issue and set it back to Accepted.

WHEN A STATUS CHANGE IS REFUSED: read the refusal message and follow it: it says what the rule needs. Never choose the other status to get past a refusal unless that status is true of the decision. Finishing, cancelling or unlinking an issue to satisfy a refusal needs the user's agreement, and an issue is never marked done or cancelled just to change a decision's status.

LINK IT FROM WHAT IT CONSTRAINS: a decision reaches the work it governs through a link from that spec or issue, not through a mention in its text. A plain task is never linked to a decision. <!-- include: decision-link --> A decision linked from a spec governs every issue of that spec, so link it from the spec when it constrains all of them and from an issue when it constrains only that one.

THE DESIGN PAGES CHANGE WITH IT: when an accepted decision changes how a part of the system works, update the design pages of that part in the same step, so they describe the target state in the present tense, with nothing on them saying what is built or planned. The work of building it goes into issues. When no design page covers that part, say so and ask the user whether to write one.

LINK THE DESIGN PAGES IT SHAPES: link the decision to each design page it shapes with the relationship `shapes`, which the page reads back as `shaped_by`. <!-- include: decision-shapes --> The link is the only record of it: write no "Shapes the design" line in the decision's text.

SUPERSEDING AN OLDER DECISION: a decision that has changed is not edited into a different one. Write the new decision, link it to the one it replaces, and mark the old one Superseded. <!-- include: decision-supersede --> A superseded decision is locked and cannot be moved back, so what was built under it still reads what it was built under. The new decision carries the `shapes` links of the old one that still hold.

<!-- include: rejected-write -->

WHEN DONE: tell the user the decision as recorded, its status, and what it is linked from.
