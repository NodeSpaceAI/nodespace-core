A decision records a choice that later work has to respect, and why it was made: what was chosen, what was turned down, and what follows from it. Its title states the decision, and its body is the text beneath it.

WHEN A CHOICE DESERVES A DECISION: record one when a choice constrains work beyond the task it came up in, when it turned down an alternative someone would reasonably propose again, or when undoing it later would be costly. A detail of one task that nothing else depends on is not a decision: it belongs in that task.

LOOK FOR AN EXISTING DECISION FIRST: <!-- include: decision-find-first --> A decision already recorded on the subject is linked, or superseded when the choice has changed. It is not written a second time.

WRITE IT: the title is the decision itself, stated as what was decided ("Sessions are stored server-side"), not as a topic ("Session storage"). The body says the context, the choice, the alternatives turned down and why, and the consequences. <!-- include: decision-create -->

ITS STATUS: a new decision is `proposed`, and it moves on only when the user agrees to it, which is theirs to say: ask, unless the user has already made the choice in this conversation. <!-- include: approval-ask-first --> Once they agree, the status says whether work is left to do: `accepted` is agreed with work outstanding, and `in_effect` is a standing rule or work already built.

A STANDING RULE OR WORK ALREADY BUILT: it goes straight from `proposed` to `in_effect`, and needs no task. <!-- include: decision-in-effect --> A decision with an unfinished task linked to it is not in effect yet.

WORK STILL TO DO: link or file the task that carries it out first, then accept the decision. Look for that task: <!-- include: decision-task-find --> When no unfinished task carries it out, ask whether to file one, and once they say yes, file it with a brief and a checklist, as Creating a Task shapes one, and in its software project when it is a change to code: <!-- include: task-create-whole --> Then link the task, found or filed, and accept: <!-- include: decision-accept --> A link from a spec does not count. While no unfinished task is linked, the decision stays `proposed`. Set an accepted decision to `in_effect` once its work is built and no linked task is unfinished. When more work is filed for it, link that task and set it back to `accepted`.

WHEN A STATUS CHANGE IS REFUSED: read the refusal message and follow it: it says what the rule needs. Never choose the other status to get past a refusal unless that status is true of the decision. Finishing, cancelling or unlinking a task to satisfy a refusal needs the user's agreement, and a task is never marked done or cancelled just to change a decision's status.

LINK IT FROM WHAT IT CONSTRAINS: a decision reaches the work it governs through a link from that spec or task, not through a mention in its text. <!-- include: decision-link --> A decision linked from a spec governs every task of that spec, so link it from the spec when it constrains all of them and from a task when it constrains only that one.

SUPERSEDING AN OLDER DECISION: a decision that has changed is not edited into a different one. Write the new decision, link it to the one it replaces, and mark the old one `superseded`. <!-- include: decision-supersede --> A superseded decision is locked and cannot be moved back, so what was built under it still reads what it was built under.

<!-- include: rejected-write -->

WHEN DONE: tell the user the decision as recorded, its status, and what it is linked from.
