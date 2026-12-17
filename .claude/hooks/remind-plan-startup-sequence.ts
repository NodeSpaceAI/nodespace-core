#!/usr/bin/env bun
/**
 * PreToolUse hook: reminds the agent that a plan carries the startup steps and
 * the final steps of the issue workflow.
 *
 * Fires before EnterPlanMode. Prints a reminder to stderr so Claude Code
 * surfaces it as a message. Context clears between planning and
 * implementation, so the implementing agent sees only the plan; the steps
 * themselves live in the skill "Working an Issue in a NodeSpace Repository"
 * (its "A PLAN FOR A LATER SESSION" paragraph) and are not repeated here.
 *
 * Exits 0 always (non-blocking).
 */

process.stderr.write(`
⚠️  PLAN MODE REMINDER: the plan MUST carry steps 1 to 4 of the work loop as its step 0 and
the final steps (STEP 12 to STEP 14) at its end, with the standards the
implementer needs inline: the implementing agent will only see the plan, not
this conversation.

Read the skill "Working an Issue in a NodeSpace Repository" and follow its
"A PLAN FOR A LATER SESSION" paragraph (steps 1 to 4 at the start, steps 12 to 14
at the end); the core commands are in "NodeSpace Core standards":
  nodespace skill get "Working an Issue in a NodeSpace Repository"
`);

process.exit(0);
